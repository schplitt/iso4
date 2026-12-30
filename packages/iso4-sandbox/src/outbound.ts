import { Buffer } from 'node:buffer'
import type { Socket } from 'node:net'
import {
  DEFAULT_MAX_FRAME_LENGTH,
  PIECED_TS_TO_RUST,
  PIECE_DATA_BYTES,
  PIECE_MAX_FRAME,
  TsToRustMessageTypes,
  assertFrameLength,
  encodePieceHead,
  encodeTsToRustFrame,
} from './ipc.js'
import type { TsToRustMessageType } from './ipc.js'

/**
 * Pieces written in one go before the event loop gets a turn.
 */
const PIECES_PER_TURN = 4

/**
 * How long the runtime may take no byte while something waits that
 * {@link Outbound.watch} was told of. The runtime's `OUTBOX_STALL_TIMEOUT` for
 * its own sending is the same: change both.
 */
const STALL_LIMIT_MS = 5_000
/**
 * How many looks at the socket make up {@link STALL_LIMIT_MS}. A time in which
 * this process was busy or asleep counts as one.
 */
const STALL_LOOKS = 5

/**
 * Whether a run message is too long for one frame. The other ones are capped
 * on their own and always go whole.
 * @param type
 * @param payload
 */
export function travelsInPieces(type: TsToRustMessageType, payload: Uint8Array): boolean {
  return payload.byteLength + 1 > PIECE_MAX_FRAME && PIECED_TS_TO_RUST.has(type)
}

/**
 * A run message that is not completely handed to the socket.
 */
interface WaitingMessage {
  type: TsToRustMessageType
  payload: Uint8Array
  /**
   * Bytes of type + payload already handed over; above zero it has begun.
   */
  sent: number
  resolve: () => void
  reject: (error: Error) => void
}

/**
 * A long frame that is never split and waits for room.
 */
interface WaitingFrame {
  frame: Buffer
  resolve: () => void
  reject: (error: Error) => void
}

/**
 * The sending side of one connection. Longer run messages go out in pieces,
 * taking turns, so other frames get in between. A long whole frame may wait
 * for room, and a run's later messages wait behind its long one; other frames
 * go straight to the socket.
 */
export class Outbound {
  /**
   * Writes the socket took in full.
   */
  writesDone = 0
  private readonly socket: Socket
  private readonly lossOf: (error: Error) => Error
  /**
   * Lanes with something waiting and long whole frames, the next one to send first.
   */
  private readonly waiting = new Set<RunLane | WaitingFrame>()
  /**
   * Sum of the sizes of all messages begun and not finished.
   */
  private begunBytes = 0
  private nextTurn: ReturnType<typeof setImmediate> | undefined
  /**
   * Pieces and long frames the socket did not take at once and has not called back for.
   */
  private piecesHeld = 0
  private readonly onStall: () => void
  /**
   * How many of the promises given to {@link watch} are open.
   */
  private watched = 0
  private lookTimer: ReturnType<typeof setTimeout> | undefined

  /**
   * @param socket
   * @param lossOf classes the error of a failed write
   * @param onStall called when the runtime takes nothing while {@link watch} looks
   */
  constructor(socket: Socket, lossOf: (error: Error) => Error, onStall: () => void) {
    this.socket = socket
    this.lossOf = lossOf
    this.onStall = onStall
  }

  /**
   * Until `sent` settles the runtime has to keep taking bytes, whosever they are.
   * @param sent
   * @returns the same promise
   */
  watch(sent: Promise<void>): Promise<void> {
    const over = (): void => {
      if (--this.watched > 0)
        return
      clearTimeout(this.lookTimer)
      this.lookTimer = undefined
    }
    sent.then(over, over)
    if (this.watched++ === 0)
      this.look(this.taken, 0)
    return sent
  }

  /**
   * Bytes the socket itself took, also of a write that is not done. The kernel
   * asks for more only once the runtime has read most of what it holds.
   */
  private get taken(): number {
    // `bytesWritten` of the socket counts what still waits in this process.
    const { _handle: handle } = this.socket as { _handle?: { bytesWritten: number, writeQueueSize: number } | null }
    return handle ? handle.bytesWritten - handle.writeQueueSize : 0
  }

  /**
   * @param before what was taken at the last look
   * @param still how many looks in a row found nothing new
   */
  private look(before: number, still: number): void {
    const timer = setTimeout(() => {
      // This side may have been busy: the socket gets a turn first.
      setImmediate(() => {
        if (this.lookTimer !== timer || this.socket.destroyed)
          return
        const now = this.taken
        const looks = now === before && !this.nothingBuffered ? still + 1 : 0
        if (looks === STALL_LOOKS)
          this.onStall()
        else
          this.look(now, looks)
      })
    }, STALL_LIMIT_MS / STALL_LOOKS)
    // Don't let this timer alone keep the event loop alive.
    timer.unref?.()
    this.lookTimer = timer
  }

  /**
   * Nothing waits here; the socket may still hold bytes.
   */
  get idle(): boolean {
    return this.waiting.size === 0
  }

  get nothingBuffered(): boolean {
    return this.socket.writableLength === 0
  }

  /**
   * Write bytes now, behind only what the socket already holds.
   * @param bytes
   * @param head bytes that go in front, in the same write
   * @param ofTurn a piece or a long frame, sent by {@link pump}
   */
  write(bytes: Uint8Array, head?: Buffer, ofTurn = false): Promise<void> {
    return new Promise<void>((resolve, reject) => {
      let counted = false
      let held = false
      const done = (error?: Error | null): void => {
        if (error) {
          const lost = this.lossOf(error)
          reject(lost)
          this.close(lost)
          return
        }
        if (!counted)
          this.writesDone++
        resolve()
        if (held)
          this.piecesHeld--
        this.pump()
      }
      if (head === undefined) {
        this.socket.write(bytes, done)
      } else {
        this.socket.cork()
        this.socket.write(head)
        this.socket.write(bytes, done)
        this.socket.uncork()
      }
      // Taken at once. The callback comes later, when a frame written next
      // would mistake this for the write it waits behind.
      if (this.socket.writable && this.socket.writableLength === 0) {
        counted = true
        this.writesDone++
      } else if (ofTurn) {
        held = true
        this.piecesHeld++
      }
    })
  }

  /**
   * Write a whole frame. A long one counts in the 64 MiB sum: it waits until
   * it fits beside the messages begun, behind those that wait for room.
   * @param frame
   */
  writeLarge(frame: Buffer): Promise<void> {
    const length = frame.byteLength - 4
    if (length <= PIECE_MAX_FRAME || (this.fits(length) && !this.anyNotBegun()))
      return this.write(frame)
    return new Promise((resolve, reject) => {
      this.waiting.add({ frame, resolve, reject })
      this.pump()
    })
  }

  private fits(length: number): boolean {
    return this.begunBytes + length <= DEFAULT_MAX_FRAME_LENGTH
  }

  private anyNotBegun(): boolean {
    for (const entry of this.waiting) {
      if ('frame' in entry || entry.queue[0]!.sent === 0)
        return true
    }
    return false
  }

  /**
   * The connection is over: fail everything that still waits.
   * @param error
   */
  close(error: Error): void {
    for (const entry of this.waiting) {
      for (const message of 'frame' in entry ? [entry] : entry.queue.splice(0))
        message.reject(error)
    }
    this.waiting.clear()
    this.begunBytes = 0
    this.stopTurns()
  }

  /**
   * Take up a lane whose first message is too long for one frame.
   * @param lane
   */
  enqueue(lane: RunLane): void {
    this.waiting.add(lane)
    this.pump()
  }

  /**
   * Forget everything a lane still holds; tells the runtime if it has begun.
   * @param lane
   */
  forget(lane: RunLane): void {
    const [first] = lane.queue
    this.waiting.delete(lane)
    if (first !== undefined && first.sent > 0) {
      this.begunBytes -= first.payload.byteLength + 1
      this.write(encodePieceHead(TsToRustMessageTypes.Piece, lane.runId, 0, 0)).catch(() => {})
    }
    for (const message of lane.queue.splice(0))
      message.resolve()
    if (this.idle)
      this.stopTurns()
    else
      this.pump()
  }

  private stopTurns(): void {
    clearImmediate(this.nextTurn)
    this.nextTurn = undefined
  }

  /**
   * Send pieces and long frames until the socket buffers one or the event loop is due a turn.
   * One may go in behind buffered frames of other runs: with those coming all
   * the time, the buffer need never be empty. Runs again from the callback of every write.
   */
  private pump(): void {
    if (this.nextTurn !== undefined)
      return
    for (let sent = 0; sent < PIECES_PER_TURN; sent++) {
      if (this.idle || (this.piecesHeld > 0 && this.socket.writable && this.socket.writableLength > 0))
        return
      this.sendPiece()
      // On a dead socket that write fails, and its callback closes this.
      if (!this.socket.writable)
        return
    }
    if (!this.idle) {
      this.nextTurn = setImmediate(() => {
        this.nextTurn = undefined
        this.pump()
      })
    }
  }

  private sendPiece(): void {
    // Once one does not fit, no later one begins before it.
    let full = false
    for (const lane of this.waiting) {
      if ('frame' in lane) {
        full ||= !this.fits(lane.frame.byteLength - 4)
        if (full)
          continue
        this.waiting.delete(lane)
        this.write(lane.frame, undefined, true).then(lane.resolve, lane.reject)
        return
      }
      const message = lane.queue[0]!
      const { type, payload, sent } = message
      const total = payload.byteLength + 1
      if (sent === 0) {
        full ||= !this.fits(total)
        if (full)
          continue
        this.begunBytes += total
      }
      const left = total - sent
      const size = Math.min(left, PIECE_DATA_BYTES)
      if (size === left)
        lane.handOver()
      const head = encodePieceHead(TsToRustMessageTypes.Piece, lane.runId, left, size)
      const written = sent === 0
        ? this.write(payload.subarray(0, size - 1), Buffer.concat([head, Buffer.of(type)]), true)
        : this.write(payload.subarray(sent - 1, sent - 1 + size), head, true)
      message.sent += size
      // To the back, so every lane gets its turn.
      this.waiting.delete(lane)
      if (message.sent < total) {
        written.catch(() => {})
        this.waiting.add(lane)
        return
      }
      written.then(message.resolve, message.reject)
      this.begunBytes -= total
      lane.queue.shift()
      this.sendWhole(lane)
      return
    }
  }

  /**
   * Send the messages that waited behind a finished one, up to the next long one.
   * @param lane
   */
  private sendWhole(lane: RunLane): void {
    for (;;) {
      const [message] = lane.queue
      if (message === undefined)
        return
      if (travelsInPieces(message.type, message.payload)) {
        this.waiting.add(lane)
        return
      }
      lane.queue.shift()
      this.write(encodeTsToRustFrame(message.type, message.payload)).then(message.resolve, message.reject)
    }
  }
}

/**
 * One run's messages, sent in the order given. `Terminate` does not go
 * through here: it overtakes.
 */
export class RunLane {
  readonly runId: number
  /**
   * What still waits; the first one is always too long for one frame.
   */
  readonly queue: WaitingMessage[] = []
  /**
   * Nothing is sent any more: a message of the run was dropped, or its id is free.
   */
  silent = false
  /**
   * The run ended or was aborted: no long message is started for it.
   */
  private over = false
  /**
   * How the socket stood when the request was handed over.
   */
  private handed: { alone: boolean, writesDone: number } | undefined
  private readonly outbound: Outbound

  constructor(outbound: Outbound, runId: number) {
    this.outbound = outbound
    this.runId = runId
  }

  /**
   * Whether the run's own request is not completely handed to the socket.
   */
  get holdsRequest(): boolean {
    const type = this.queue[0]?.type
    return type === TsToRustMessageTypes.Run || type === TsToRustMessageTypes.PrefixRun
  }

  /**
   * The lane's first message, a run's request, is about to go to the socket whole.
   */
  handOver(): void {
    this.handed ??= {
      alone: this.outbound.nothingBuffered,
      writesDone: this.outbound.writesDone,
    }
  }

  /**
   * After a failed write: whether the request certainly never went out whole.
   * Buffered frames go out in one batch once the write before them is done,
   * and a failed batch does not say which of its frames got out. A frame
   * that failed alone, or before that batch was handed over, never did.
   */
  get requestLost(): boolean {
    return this.handed === undefined || this.handed.alone || this.outbound.writesDone === this.handed.writesDone
  }

  /**
   * Send a message, or queue it behind what waits. Settles once the socket
   * took all of it, or it was dropped. Throws when it is over the frame limit.
   * @param type
   * @param payload
   */
  send(type: TsToRustMessageType, payload: Uint8Array): Promise<void> {
    assertFrameLength(payload.byteLength + 1)
    const long = travelsInPieces(type, payload)
    if (long && this.over)
      this.silent = true
    if (this.silent)
      return Promise.resolve()
    if (!long && this.queue.length === 0) {
      this.handOver()
      return this.outbound.write(encodeTsToRustFrame(type, payload))
    }
    return new Promise((resolve, reject) => {
      this.queue.push({ type, payload, sent: 0, resolve, reject })
      if (this.queue.length === 1)
        this.outbound.enqueue(this)
    })
  }

  /**
   * The run ended or was aborted: drop what still waits.
   */
  drop(): void {
    this.over = true
    if (this.queue.length === 0)
      return
    this.silent = true
    this.outbound.forget(this)
  }

  /**
   * The run's id is free for another run, whose messages a late one of this run
   * would hit: from here on nothing is sent, however short.
   */
  end(): void {
    this.drop()
    this.silent = true
  }
}
