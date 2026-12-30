import type { Buffer } from 'node:buffer'
import { createConnection } from 'node:net'
import type { Socket } from 'node:net'
import {

  FrameReader,
  HelloStatus,
  VERSION,
  PeerRole,
  assertFrameLength,

  RustToTsMessageTypes,
  TsToRustMessageTypes,
  decodeBridgeCallPayload,
  decodeHelloFront,
  decodeHelloPayload,
  decodeStatsPayload,
  bridgeErrorPayloadFromUnknown,
  encodeBridgeResponsePayload,
  encodeAuthenticatePayload,
  encodeDisposePrefixPayload,
  encodePrecompilePayload,
  encodePrefixRunPayload,
  encodeRunPayload,
  encodeTerminatePayload,
  encodeTsToRustFrame,
  decodeRunCompletePayload,
  peekBridgeCallId,
  peekBridgeCallRunId,
  peekRequestId,
  peekRunCompletionBackgroundFlags,
  peekRunCompletionRunId,
  peekRunCompletionSlotAllowance,
  STREAM_CHUNK_MAX_BYTES,
  STREAM_CREDIT_WINDOW_BYTES,
  decodeStreamCancelPayload,
  decodeStreamChunkPayload,
  decodeStreamEndPayload,
  decodeStreamPullPayload,
  encodeStreamCancelPayload,
  encodeStreamChunkPayload,
  encodeStreamEndPayload,
  encodeStreamPullPayload,
  decodeImportKey,
} from './ipc'
import type { WireHeapLimits, BridgeTarget, CallPayload, DecodedRunComplete, GlobalDefPayload, HelloPayload, ImportBindingPayload, ImportRebindPayload, RustToTsFrame, RuntimeStatsPayload } from './ipc'
import { Outbound, RunLane } from './outbound'
import type { HostExportFunction, ResourceLimits } from './types.js'
import type { ImportHandlerMap } from './imports.js'
import { deserializeValue, serializationProbe, serializeHostValue } from './v8-codec.js'
import type { StreamSourceRegistry } from './web-codec.js'
import { OutboundStreamRegistry, brandKeyForToken } from './web-codec.js'

export interface RuntimeIpcClientOptions {
  socketPath: string
  /**
   * The sandbox's random descriptor token (16 bytes), sent in the
   * `Authenticate` frame. The runtime rehydrates only host-type descriptors
   * stamped with the brand key derived from it — see `web-codec.ts`. One token
   * per sandbox, shared by every pooled connection.
   */
  descriptorToken: Uint8Array
  /**
   * Called with the concurrency allowance of a `Result`, unless a newer one
   * was taken before. `createSandbox` points it at the run pool; `0` means the
   * runtime has no opinion.
   */
  onSlotAllowance?: (allowance: number) => void
  /**
   * Run id counter shared by every connection of one sandbox, so a run id
   * names one run in the child. Without it the connection counts on its own.
   */
  runIds?: RunIdCounter
}

/**
 * The last run id handed out; `createSandbox` shares one per sandbox.
 */
export interface RunIdCounter {
  last: number
}

/**
 * What the host knows about one run, kept by the caller so it survives a
 * throw. `started: false` is a promise that no sandbox code ran for the run.
 */
export interface RunProgress {
  started: boolean
}

export interface RawRunResult {
  result: Uint8Array
  /**
   * Present when the Result reported post-Result work (`waitUntil` grace
   * and/or outbound streams): the run continues runtime-side and this
   * settles when its `RunComplete` frame arrives — `undefined` on
   * connection loss. The run's slot is already free; the post-Result
   * frames ride the shared connection, routed by run id.
   */
  epilogue?: Promise<DecodedRunComplete | undefined>
  /**
   * Whether the flags carried the `waitUntil` bit — the caller exposes
   * `result.waitUntil` only then (a streaming-only epilogue is invisible).
   */
  graceWork: boolean
  /**
   * The run's outbound-stream registry: Result decode binds `bodyStream`
   * handles to `ReadableStream`s through it.
   */
  outStreams: OutboundStreamRegistry
  /**
   * Bridge calls skipped because the run was already aborted; their records
   * decode as `dropped`.
   */
  droppedCallIds?: ReadonlySet<number>
}

/**
 * Reads a run's `Result` before the next frame is routed. Throws only a
 * {@link PayloadDecodeError}, which ends the connection as a desync.
 */
export type ReadResult = (raw: Pick<RawRunResult, 'result' | 'outStreams' | 'droppedCallIds'>) => void

/**
 * Dispatches a bridge call to the host-configured handler. Global calls
 * (`targetKind = 0`) resolve by `exportName` against the per-run globals
 * map; host-import calls (`targetKind = 1`) arrive with their specifier and
 * function-leaf path already resolved by the runtime and route through the
 * per-run import handler map (see `imports.ts`).
 */
export type BridgeCallDispatcher = (target: BridgeTarget, args: unknown[]) => Promise<unknown>

export type { ResourceLimits }

/**
 * How long the caller of a HARD-aborted run waits for Rust's `ERR_ABORTED`
 * Result. Without that answer, the connection is torn down once no byte came
 * in for as long.
 *
 * SOFT aborts arm no fallback: a run spinning synchronously until its
 * `cpuTimeMs` cap legitimately cannot answer one until its own limits end the
 * turn, and tearing the connection down for that would fail every co-resident
 * run of a healthy runtime.
 */
const TERMINATE_GRACE_MS = 100

/**
 * How long the answer to a HARD `Terminate` may take while bytes keep coming
 * in: it can wait behind large messages. Then the connection is torn down.
 */
const ANSWER_LIMIT_MS = 5_000

/**
 * How long `connect()` waits for the runtime's `Hello` frame before giving up.
 * The runtime answers a handshake without touching V8 (the probe is computed
 * once at process start), so this only bites when the binary is wedged.
 */
const HELLO_TIMEOUT_MS = 5_000

/**
 * Shared placeholder for `RunEntry` callbacks between wiring phases —
 * allocating fresh `() => {}` closures per run is avoidable hot-path churn.
 */
function NOOP(): void {}

/**
 * Thrown when the connection handshake fails: no answer in time, another
 * runtime version (`code` `ERR_VERSION_MISMATCH`) or a V8 serialization
 * format this Node cannot read. Internal — `@iso4/sandbox`
 * does not export this type; it reaches callers as a plain `Error` with
 * `name = 'Iso4HandshakeError'`.
 */
export class HandshakeError extends Error {
  readonly code?: 'ERR_VERSION_MISMATCH'

  constructor(message: string, code?: 'ERR_VERSION_MISMATCH') {
    super(`[@iso4/sandbox] ${message}`)
    this.name = 'Iso4HandshakeError'
    if (code !== undefined)
      this.code = code
  }
}

/**
 * The runtime did not answer the handshake in time. Unlike the
 * other handshake failures this is one of the connection, not of the two sides.
 */
export class HandshakeTimeoutError extends HandshakeError {}

/**
 * Thrown out of a run that was aborted and has no Result for its caller: the
 * request was never sent whole, the hard abort got no answer within
 * {@link TERMINATE_GRACE_MS}, or the connection ended first. After a lost
 * connection the client is marked unusable so the pool replaces it rather
 * than reusing a half-dead slot. `index.ts` catches this and synthesizes the
 * `ERR_ABORTED` `RunResult`. When the graceful path succeeds instead, no error
 * is thrown — the real `ERR_ABORTED` Result flows back through the router.
 */
export class RunAbortedError extends Error {
  /**
   * The value passed to `AbortController.abort(reason)`, if any.
   */
  readonly reason?: unknown
  /**
   * Set when the runtime has not answered yet: resolves once it has, or never
   * will. Until then the run keeps its places.
   */
  readonly answered?: Promise<void>
  constructor(reason?: unknown, answered?: Promise<void>) {
    super('run was aborted')
    this.name = 'RunAbortedError'
    this.reason = reason
    if (answered !== undefined)
      this.answered = answered
  }
}

/**
 * Thrown when a frame arrives that cannot belong to any run in flight on this
 * connection: a `Result` or `RunComplete` carrying a run id nothing here is
 * waiting on, a frame type with no place in the protocol, or bytes that do
 * not decode. Either way the two sides have lost agreement about what this connection is doing, so
 * nothing it delivers from now on can be attributed with confidence.
 *
 * The connection is torn down before this propagates — every run in flight on
 * it fails with this error — because a peer that is mid-run on someone else's
 * frames must never be handed to the next caller. `index.ts` catches this and
 * synthesizes the `ERR_PROTOCOL_DESYNC` `RunResult`.
 */
export class ProtocolDesyncError extends Error {
  constructor(message: string, options?: ErrorOptions) {
    super(`[@iso4/sandbox] ${message}`, options)
    this.name = 'Iso4ProtocolDesyncError'
  }
}

/**
 * The connection to the runtime failed: it could not be opened, its socket
 * broke, or this side gave it up. Keeps the `message` and `code` of the error
 * behind it. Not used for {@link RuntimeIpcClient.dispose}.
 */
export class ConnectionLostError extends Error {
  readonly code: string | undefined
  /**
   * This side closed a connection that still worked.
   */
  readonly givenUp: boolean

  constructor(from: Error & { code?: string }, givenUp = false) {
    super(from.message, { cause: from })
    this.code = from.code
    this.givenUp = givenUp
  }
}

/**
 * The other side ended the connection: the process died, or closed the socket.
 */
export class PeerLostError extends ConnectionLostError {
  /**
   * Every whole frame the peer sent was read before the connection ended.
   */
  readonly sawEverything: boolean

  constructor(from: Error & { code?: string }, sawEverything: boolean) {
    super(from)
    this.sawEverything = sawEverything
  }
}

type SocketError = Error & { code?: string, syscall?: string }

const PEER_LOST_CODES: ReadonlySet<string | undefined> = new Set(['EPIPE', 'ECONNRESET', 'ECONNREFUSED'])

/**
 * Per-run routing state, keyed by `runId` in {@link RuntimeIpcClient.runs}.
 * One entry exists from the moment the run's request frame is written until
 * its final frame (`Result`, or `RunComplete` when `waitUntil` work ran)
 * settles it — the router consults nothing else, so several runs can be in
 * flight on one connection and every frame finds its owner by run id alone.
 */
interface RunEntry {
  readResult: ReadResult | undefined
  progress: RunProgress
  /**
   * Everything sent for the run except `Terminate` goes through here.
   */
  lane: RunLane
  dispatcher: BridgeCallDispatcher | undefined
  streams: StreamSourceRegistry | undefined
  /**
   * Outbound (sandbox → host) streamed result bodies.
   */
  outStreams: OutboundStreamRegistry
  signal: AbortSignal | undefined
  hardAbortSignal: AbortSignal | undefined
  /**
   * When the hard `Terminate` was sent, on the monotonic clock.
   */
  hardAbortedAt?: number
  /**
   * The caller was told `aborted` before the runtime answered: the answer is
   * taken and thrown away.
   */
  givenUp: boolean
  /**
   * Ends the wait for the request's write when the caller is told.
   */
  onGivenUp?: () => void
  /**
   * The runtime said that the run's code may start. `progress.started` can be
   * `true` without that.
   */
  announced: boolean
  /**
   * callIds of BridgeCall frames skipped after the run's signal fired.
   */
  droppedCallIds?: Set<number>
  resolve: (result: RawRunResult) => void
  reject: (error: Error) => void
  /**
   * The prefix a `PrefixRun` calls.
   */
  prefixId: string | undefined
  /**
   * Settles once the request is handed to the socket or dropped.
   */
  requestOut: Promise<void>
  /**
   * Resolves once the runtime has answered the run, or never will; it can come
   * after the caller was told `aborted`.
   */
  settled: Promise<void>
  /**
   * Resolves {@link settled}.
   */
  settle: () => void
  /**
   * Set by a disposal that waits for this run's `Started`.
   */
  onStarted?: () => void
  /**
   * Present once the run's Result reported pending `waitUntil` work: settles
   * the epilogue promise handed to the caller. Its presence also marks the
   * entry as grace-phase — a second `Result` for it is desync, and teardown
   * resolves it `undefined` instead of rejecting (the run's value was already
   * delivered, so nothing user-facing is allowed to fail).
   */
  epilogue?: (report: DecodedRunComplete | undefined) => void
  /**
   * Removes the abort wiring installed for the current phase (mid-run:
   * Terminate + teardown fallback timer; grace phase: Terminate only).
   * Called at every settle point, including connection teardown.
   */
  detachAbort: () => void
}

/**
 * A pending `precompile()` or `stats()` request: both are answered by exactly
 * one payload-only frame with no run id, so the router matches replies to
 * requests in FIFO order per expected frame type.
 */
interface ControlWaiter {
  expects: number
  resolve: (payload: Uint8Array) => void
  reject: (error: Error) => void
}

export class RuntimeIpcClient {
  private readonly socket: Socket
  private readonly reader: FrameReader
  private readonly outbound: Outbound
  private disposed = false
  /**
   * Set when this connection was torn down (abort fallback, desync, peer
   * close). A broken client must not be returned to the pool's idle list —
   * the connection registry checks `usable` and drops it instead.
   */
  private broken = false
  /**
   * The peer closed its end of the socket.
   */
  private peerEnded = false

  /**
   * Runs in flight on this connection, keyed by run id — the router's only
   * routing table. Several runs share one connection; every frame finds its
   * owner by run id alone.
   */
  private readonly runs = new Map<number, RunEntry>()

  /**
   * Hard-aborted runs without their `Result`, oldest abort first.
   */
  private readonly unanswered = new Set<RunEntry>()
  /**
   * When bytes last came in while {@link unanswered} had a run, on the monotonic clock.
   */
  private lastReceived = 0
  private answerTimer: ReturnType<typeof setTimeout> | undefined

  /**
   * How many of {@link runs} are in their `waitUntil` grace phase. A counter
   * rather than a scan so {@link load} stays O(1).
   */
  private graceRuns = 0

  /**
   * Disposals held back until the calls before them are safe; each entry ends
   * its wait.
   */
  private readonly waitingDisposals = new Set<() => void>()

  /**
   * What the pool's per-connection cap bounds: foreground runs plus in-flight
   * control requests, waiting disposals included. Grace-phase runs are
   * deliberately excluded — counting an epilogue for its whole grace wall
   * opens fresh connections (2 runtime threads each) for traffic that rides
   * an existing one, and their frames are mux-routed by run id anyway. The
   * counts move synchronously from the call that adds them
   * (`runRawCode`/`prefixRun`/`precompile`), which keeps the pool's same-tick
   * load observation exact.
   */
  get load(): number {
    return (
      this.runs.size - this.graceRuns
      + this.requestWaiters.size
      + this.controlWaiters.length
      + this.waitingDisposals.size
    )
  }

  /**
   * Nothing is routed here at all — grace phases included — and nothing is
   * left to send, here or in the socket's write buffer. The pool reaps only
   * quiescent connections, so closing one never drops a frame already written.
   */
  get quiescent(): boolean {
    return this.load === 0 && this.graceRuns === 0 && this.outbound.idle && this.socket.writableLength === 0
  }

  /**
   * Pending `stats()` requests, FIFO — sound because the runtime answers
   * `Stats` inline in its demux loop, so replies come back in request
   * order. See {@link ControlWaiter}.
   */
  private readonly controlWaiters: ControlWaiter[] = []

  /**
   * Pending `precompile()` and `disposePrefix()` requests keyed by their wire
   * `requestId`, so a reply is matched by id and never by arrival order.
   */
  private readonly requestWaiters = new Map<number, {
    expects: number
    resolve: (payload: Uint8Array) => void
    reject: (error: Error) => void
  }>()

  /**
   * Session brand key for host-type descriptors written on this connection.
   */
  private readonly brandKey: string
  /**
   * Set by {@link connect} — see `RuntimeIpcClientOptions.onSlotAllowance`.
   */
  private onSlotAllowance: ((allowance: number) => void) | undefined
  /**
   * Set by {@link connect} — see `RuntimeIpcClientOptions.runIds`.
   */
  private runIds: RunIdCounter = { last: 0 }

  private constructor(socket: Socket, brandKey: string) {
    this.socket = socket
    this.brandKey = brandKey
    this.reader = new FrameReader()
    this.outbound = new Outbound(socket, (error) => this.lossOf(error), () => {
      this.abortConnection(new ConnectionLostError(new Error(
        '[@iso4/sandbox] connection torn down: the runtime stopped taking bytes',
      ), true))
    })
    socket.on('data', (chunk: Buffer) => {
      if (this.unanswered.size > 0)
        this.lastReceived = performance.now()
      this.reader.push(chunk)
    })
    // Every one of these is a connection that cannot serve another run, so each
    // marks the client broken as well as closing the reader — the router loop
    // observes the close and fails everything in flight. Without the flag the
    // pool reads `usable === true` off a dead socket and recycles it forever
    // (the peer-close path never goes through `abortConnection`).
    socket.once('error', (error: SocketError) => {
      this.broken = true
      // A read reports the peer's reset only after the last byte it sent; a
      // failed write can leave bytes unread.
      const sawEverything = error.code === 'ECONNRESET' && error.syscall === 'read' && socket.readableLength === 0
      if (this.disposed)
        this.reader.close(error)
      else if (PEER_LOST_CODES.has(error.code))
        this.reader.close(new PeerLostError(error, sawEverything))
      else
        this.reader.close(new ConnectionLostError(error))
    })
    socket.once('end', () => {
      this.broken = true
      this.peerEnded = true
      this.reader.close(new PeerLostError(new Error('socket ended'), true))
    })
    socket.once('close', () => {
      this.broken = true
      this.reader.close(new Error('socket closed'))
    })
  }

  /**
   * A client is usable while its connection is intact. Once an in-flight abort
   * (or a dispose, or a desync) tears the socket down it becomes unusable and
   * the pool must replace it.
   *
   * The socket is consulted directly as well as the `broken` flag: a socket can
   * be destroyed without either handler above having run yet (a synchronous
   * `destroy()` earlier in the same tick), and a recycled dead connection fails
   * every future run drawn from that slot.
   */
  get usable(): boolean {
    return (
      !this.disposed
      && !this.broken
      && !this.socket.destroyed
      && !this.socket.closed
    )
  }

  /**
   * Open a connection and complete the handshake.
   *
   * Values cross this socket as V8 serialization blobs, so both V8s must agree
   * on the serialization format version. Each side sends a probe (a serialized
   * `null`, whose second byte is the writer's format version) in the handshake
   * and the mismatch is fatal here — once per connection — rather than
   * corrupting a value mid-run. The runtime answers with exactly one `Hello`
   * frame; anything else tears the connection down. Once the handshake is
   * done the connection's frame router starts and owns the reader for the
   * connection's lifetime.
   * @param options
   */
  static async connect(options: RuntimeIpcClientOptions): Promise<RuntimeIpcClient> {
    const socket = await connectSocket(options.socketPath)
    const client = new RuntimeIpcClient(socket, brandKeyForToken(options.descriptorToken))
    client.onSlotAllowance = options.onSlotAllowance
    if (options.runIds)
      client.runIds = options.runIds

    try {
      await client.write(
        encodeTsToRustFrame(
          TsToRustMessageTypes.Authenticate,
          encodeAuthenticatePayload({
            version: VERSION,
            role: PeerRole.Node,
            probe: serializationProbe(),
            descriptorToken: options.descriptorToken,
          }),
        ),
      )
      await client.awaitHello()
    } catch (error) {
      // A failed handshake is not an orderly close: end without `Close`.
      client.broken = true
      await client.dispose()
      if (error instanceof HandshakeError || error instanceof ConnectionLostError)
        throw error
      // A first frame that cannot be read.
      throw new ConnectionLostError(error as Error)
    }

    client.routeFrames()
    return client
  }

  /**
   * Read and validate the runtime's `Hello` frame.
   *
   * Three ways this fails, all fatal and all reported with the same actionable
   * remedy — the host package and the native binary are released in lockstep
   * (`docs/protocol.md` §8), so a mismatch means they are out of sync:
   * the runtime reports a bad status, the frame never arrives, or the
   * runtime's own probe cannot be read by this Node.
   */
  private async awaitHello(): Promise<void> {
    let timer: ReturnType<typeof setTimeout> | undefined
    const frame = await Promise.race([
      this.reader.readRustToTsFrame(),
      new Promise<never>((_resolve, reject) => {
        timer = setTimeout(() => {
          reject(new HandshakeTimeoutError(
            `V8 runtime did not answer the handshake within ${HELLO_TIMEOUT_MS}ms`,
          ))
        }, HELLO_TIMEOUT_MS)
        timer.unref?.()
      }),
    ]).finally(() => {
      if (timer !== undefined)
        clearTimeout(timer)
    })

    if (frame.messageType !== RustToTsMessageTypes.Hello) {
      throw new HandshakeError(
        `expected a Hello frame from the V8 runtime, got message type 0x${
          frame.messageType.toString(16).padStart(2, '0')
        }`,
      )
    }

    // The front never moves, so another version is named even if the rest differs.
    let front: { status: number, version: string } | undefined
    try {
      front = decodeHelloFront(frame.payload)
    } catch {
      // The full decode below reports a short payload.
    }
    if (front?.status === HelloStatus.VersionMismatch) {
      throw new HandshakeError(
        `version mismatch: @iso4/sandbox is ${VERSION}, the iso4-v8 binary is ${front.version}. `
        + `Install @iso4/sandbox and @iso4/v8-* at the same version.`,
        'ERR_VERSION_MISMATCH',
      )
    }

    let hello: HelloPayload
    try {
      hello = decodeHelloPayload(frame.payload)
    } catch (error) {
      throw new HandshakeError(
        `the V8 runtime's Hello frame does not match this host's layout `
        + `(${error instanceof Error ? error.message : String(error)}). `
        + `Update @iso4/sandbox and @iso4/v8-* together — they are released in lockstep.`,
      )
    }
    if (hello.status !== HelloStatus.Ok) {
      throw new HandshakeError(
        hello.message.length > 0
          ? hello.message
          : `V8 runtime rejected the handshake (status ${hello.status})`,
      )
    }

    // Prove empirically — not just from the version byte — that this Node can
    // read what the runtime writes.
    try {
      if (deserializeValue(hello.probe) !== null)
        throw new Error('probe did not decode to null')
    } catch (error) {
      throw new HandshakeError(
        `V8 serialization format mismatch: this Node cannot read values written by the `
        + `iso4-v8 binary (${error instanceof Error ? error.message : String(error)}). `
        + `Update @iso4/sandbox and @iso4/v8-* together — they are released in lockstep.`,
      )
    }
  }

  private nextRunIdValue(): number {
    // Wraps at 2³²-1 back to 0. `>>> 0` and not `& 0xffffffff`: `&` coerces
    // through ToInt32, so `(0x7fffffff + 1) & 0xffffffff` is -2147483648, which
    // `writeU32` then rejects with ERR_OUT_OF_RANGE — killing every subsequent
    // run on the sandbox for the next 2³¹ increments.
    //
    // Run id 0 is skipped (it disables stream-frame run validation on both
    // sides), and so is any id still routing in `runs` — after a wrap, a
    // rolled-over id colliding with a live run would splice two runs' frames
    // together.
    const ids = this.runIds
    do {
      ids.last = (ids.last + 1) >>> 0
    } while (ids.last === 0 || this.runs.has(ids.last))
    return ids.last
  }

  // `globals` is the wire-shaped `GlobalDefPayload[]` produced by
  // `processGlobals()` in index.ts — Rust installs each kind natively.
  // `dispatch` is the separate `name → handler` map the client routes incoming
  // global `BridgeCall` frames through: plain functions under their own name,
  // `BridgeWithShim` handlers under their private `__iso4_<name>_h` key.
  // `importDispatch` routes import-targeted frames by (specifier, leaf path).
  async runRawCode(
    code: string,
    options?: {
      filename?: string
      heap?: WireHeapLimits
      limits?: ResourceLimits
      globals?: readonly GlobalDefPayload[]
      dispatch?: Record<string, HostExportFunction>
      imports?: readonly ImportBindingPayload[]
      importDispatch?: ImportHandlerMap
      signal?: AbortSignal
      hardAbortSignal?: AbortSignal
      call?: CallPayload
      streams?: StreamSourceRegistry
      progress?: RunProgress
      readResult?: ReadResult
    },
  ): Promise<RawRunResult> {
    if (this.disposed)
      throw new Error('runtime IPC client is disposed')

    const runId = this.nextRunIdValue()
    return this.executeRun(
      runId,
      TsToRustMessageTypes.Run,
      encodeRunPayload({
        runId,
        code,
        filename: options?.filename,
        heap: options?.heap,
        limits: options?.limits,
        globals: options?.globals,
        imports: options?.imports,
        call: options?.call,
      }),
      makeDispatcher(options?.dispatch ?? {}, options?.importDispatch),
      options?.signal,
      options?.hardAbortSignal,
      options?.streams,
      options?.progress,
      options?.readResult,
    )
  }

  async prefixRun(
    options: {
      prefixId: string
      hash: Uint8Array
      limits?: ResourceLimits
      globals?: readonly GlobalDefPayload[]
      dispatch?: Record<string, HostExportFunction>
      importRebinds?: readonly ImportRebindPayload[]
      importDispatch?: ImportHandlerMap
      signal?: AbortSignal
      hardAbortSignal?: AbortSignal
      call: CallPayload
      streams?: StreamSourceRegistry
      progress?: RunProgress
      readResult?: ReadResult
    },
  ): Promise<RawRunResult> {
    if (this.disposed)
      throw new Error('runtime IPC client is disposed')

    const runId = this.nextRunIdValue()
    return this.executeRun(
      runId,
      TsToRustMessageTypes.PrefixRun,
      encodePrefixRunPayload({
        prefixId: options.prefixId,
        hash: options.hash,
        limits: options.limits,
        globals: options.globals,
        importRebinds: options.importRebinds,
        call: options.call,
        runId,
      }),
      makeDispatcher(options.dispatch ?? {}, options.importDispatch),
      options.signal,
      options.hardAbortSignal,
      options.streams,
      options.progress,
      options.readResult,
      options.prefixId,
    )
  }

  /**
   * Shared body of `runRawCode` and `prefixRun`: register the run with the
   * router, write its request frame, start its stream pumps, and await its
   * settlement. Registration happens *before* the write so the router can
   * never see a frame for a run it does not know yet.
   *
   * ── In-flight abort (soft and hard) ────────────────────────────────────────
   * When `signal` fires mid-run — including while a bridge call is in flight —
   * we send a SOFT `Terminate` frame (runId + mode 0) and keep the connection
   * routing. The runtime abandons the run at its next turn boundary: nothing
   * is interrupted mid-execution, the instance survives, and a real
   * `ERR_ABORTED` `Result` (carrying duration, CPU time, and the bridge
   * records collected so far) flows back through the router. No fallback
   * timer: a run spinning synchronously until its `cpuTimeMs` cap legitimately
   * cannot answer a soft abort until its own limits end the turn — that is
   * the documented soft-abort contract, and tearing the connection down for
   * it would fail every co-resident run for a healthy runtime.
   *
   * When `hardAbortSignal` fires, we send a HARD `Terminate` (mode 1): the
   * runtime interrupts executing JS immediately (tainting the instance when
   * the kill lands mid-turn) or abandons a suspended run exactly like soft.
   * With no Result within {@link TERMINATE_GRACE_MS} this run rejects
   * `RunAbortedError`, which `index.ts` maps to a synthesized `ERR_ABORTED`
   * `RunResult`, and its answer is thrown away when it comes. A connection
   * that stays silent for that time, or owes the answer after
   * {@link ANSWER_LIMIT_MS}, is torn down: the reader closes, every run in
   * flight fails, and Rust observes EOF (see DESIGN.md §14.7). Any late
   * `BridgeResponse` from an orphaned handler is harmless on every path:
   * routed connections discard it runtime-side (stale callId), a torn-down
   * socket is gone.
   *
   * While a long request is still going out in pieces the runtime knows no
   * run to stop: either abort drops the request and settles here at once.
   * @param runId
   * @param type `Run` or `PrefixRun`
   * @param payload the encoded request
   * @param dispatcher
   * @param signal
   * @param hardAbortSignal
   * @param streams
   * @param progress updated as the run goes, final once this settles
   * @param readResult reads the result before the next frame is routed; what it throws ends the connection
   * @param prefixId the prefix a `PrefixRun` calls
   */
  private async executeRun(
    runId: number,
    type: typeof TsToRustMessageTypes.Run | typeof TsToRustMessageTypes.PrefixRun,
    payload: Buffer,
    dispatcher: BridgeCallDispatcher | undefined,
    signal?: AbortSignal,
    hardAbortSignal?: AbortSignal,
    streams?: StreamSourceRegistry,
    progress: RunProgress = { started: false },
    readResult?: ReadResult,
    prefixId?: string,
  ): Promise<RawRunResult> {
    assertFrameLength(payload.byteLength + 1)
    const lane = new RunLane(this.outbound, runId)
    const entry: RunEntry = {
      readResult,
      progress,
      lane,
      dispatcher,
      streams,
      outStreams: new OutboundStreamRegistry({
        pull: (streamId, credit) => {
          lane.send(
            TsToRustMessageTypes.StreamPull,
            encodeStreamPullPayload(runId, streamId, credit),
          ).catch(() => {})
        },
        cancel: (streamId, reason) => {
          lane.send(
            TsToRustMessageTypes.StreamCancel,
            encodeStreamCancelPayload(runId, streamId, reason),
          ).catch(() => {})
        },
      }),
      signal,
      hardAbortSignal,
      givenUp: false,
      announced: false,
      resolve: NOOP,
      reject: NOOP,
      prefixId,
      requestOut: Promise.resolve(),
      settled: Promise.resolve(),
      settle: NOOP,
      detachAbort: NOOP,
    }
    const outcome = new Promise<RawRunResult>((resolve, reject) => {
      entry.resolve = resolve
      entry.reject = reject
    })
    // A teardown can reject `outcome` during the request write below, before
    // the `await outcome` handler is attached — this handler keeps that window
    // from surfacing as an unhandled rejection (the real await still observes it).
    outcome.catch(NOOP)
    entry.settled = new Promise((resolve) => {
      entry.settle = resolve
    })
    const gaveUp = hardAbortSignal && new Promise<void>((resolve) => {
      entry.onGivenUp = resolve
    })
    let graceTimer: ReturnType<typeof setTimeout> | undefined
    // The request never reached the runtime as a whole, so nothing ran.
    let unsent = false
    const dropRequest = (): boolean => {
      if (!lane.holdsRequest)
        return false
      unsent = true
      this.runs.delete(runId)
      entry.detachAbort()
      lane.end()
      entry.reject(new Error('run was aborted'))
      entry.settle()
      return true
    }
    // Ask Rust to stop and send a real ERR_ABORTED Result. Fire-and-forget:
    // if the write fails the socket is already broken and a reader error
    // resolves the run anyway.
    const beginSoftAbort = (): void => {
      if (dropRequest())
        return
      this.write(
        encodeTsToRustFrame(
          TsToRustMessageTypes.Terminate,
          encodeTerminatePayload(runId, false),
        ),
      ).catch(() => {
        // Socket already gone — nothing to terminate.
      })
      lane.drop()
    }
    const beginHardAbort = (): void => {
      if (dropRequest())
        return
      entry.hardAbortedAt = performance.now()
      this.unanswered.add(entry)
      this.write(
        encodeTsToRustFrame(
          TsToRustMessageTypes.Terminate,
          encodeTerminatePayload(runId, true),
        ),
      ).catch(() => {
        // Socket already gone — nothing to terminate.
      })
      lane.drop()
      graceTimer = setTimeout(() => this.giveUp(entry), TERMINATE_GRACE_MS)
      // Don't let the grace timer alone keep the event loop alive.
      graceTimer.unref?.()
      this.watchForAnswers()
    }
    if (signal !== undefined || hardAbortSignal !== undefined) {
      if (signal !== undefined && !signal.aborted)
        signal.addEventListener('abort', beginSoftAbort, { once: true })
      if (hardAbortSignal !== undefined && !hardAbortSignal.aborted)
        hardAbortSignal.addEventListener('abort', beginHardAbort, { once: true })
      entry.detachAbort = () => {
        signal?.removeEventListener('abort', beginSoftAbort)
        hardAbortSignal?.removeEventListener('abort', beginHardAbort)
        if (graceTimer !== undefined)
          clearTimeout(graceTimer)
      }
    }
    this.runs.set(runId, entry)

    try {
      try {
        const written = lane.send(type, payload)
        entry.requestOut = written
        // A signal that fired between the run-entry check in index.ts and here
        // has no listener above. The runtime registers the run's route before
        // dispatching it, so a Terminate right behind the request lands.
        if (hardAbortSignal?.aborted)
          beginHardAbort()
        else if (signal?.aborted)
          beginSoftAbort()
        // A runtime that reads nothing keeps the write open as well.
        await (gaveUp === undefined ? written : Promise.race([written, gaveUp]))
      } catch (error) {
        unsent = lane.requestLost || (error as { code?: string }).code === 'ERR_STREAM_DESTROYED'
        throw error
      }
      // The frame carrying stream handles is on the wire; start their pumps.
      if (!unsent && !entry.givenUp)
        this.activateStreams(streams, lane)
    } catch (error) {
      if (this.runs.delete(runId)) {
        this.unanswered.delete(entry)
        entry.detachAbort()
        entry.reject(error instanceof Error ? error : new Error(String(error)))
        entry.settle()
      }
    }

    try {
      return await outcome
    } catch (error) {
      // No frame said the run started. That proves it did not only if the run
      // was never sent or nothing the peer sent was missed.
      if (!unsent && !(error instanceof PeerLostError && error.sawEverything))
        progress.started = true
      // Teardown rejections arrive here as whatever closed the connection.
      // Translate any error observed once a signal has fired into a
      // distinguishable abort — carrying the abort reason — so the caller
      // resolves an aborted RunResult.
      const answered = entry.givenUp ? entry.settled : undefined
      if (signal?.aborted)
        throw new RunAbortedError(signal.reason, answered)
      if (hardAbortSignal?.aborted)
        throw new RunAbortedError(hardAbortSignal.reason, answered)
      throw error
    }
  }

  /**
   * Tell the caller `aborted` without the runtime's answer. The run keeps its
   * entry, and with it its id and its place, until the answer or the
   * connection's end.
   * @param entry
   */
  private giveUp(entry: RunEntry): void {
    entry.givenUp = true
    entry.readResult = undefined
    entry.detachAbort()
    entry.detachAbort = NOOP
    entry.reject(new Error('run was aborted'))
    entry.onGivenUp?.()
  }

  /**
   * Arrange the next look at the answers that hard-aborted runs still miss.
   * The oldest one decides: no later abort can put its end off.
   */
  private watchForAnswers(): void {
    const [oldest] = this.unanswered
    if (oldest === undefined || this.answerTimer !== undefined)
      return
    const { silent, late } = this.answerLimits(oldest)
    this.answerTimer = setTimeout(() => {
      this.answerTimer = undefined
      const seen = this.lastReceived
      // This side may have been busy: the socket gets a turn before the runtime is called silent.
      setImmediate(() => this.checkForAnswers(seen))
    }, Math.max(0, Math.min(silent, late) - performance.now()))
    // Don't let this timer alone keep the event loop alive.
    this.answerTimer.unref?.()
  }

  private checkForAnswers(seen: number): void {
    const [oldest] = this.unanswered
    if (oldest === undefined || this.broken)
      return
    const { silent, late } = this.answerLimits(oldest)
    const now = performance.now()
    if (now < late && (now < silent || this.lastReceived !== seen)) {
      this.watchForAnswers()
      return
    }
    this.abortConnection(new ConnectionLostError(new Error(
      '[@iso4/sandbox] connection torn down: an aborted run got no answer from the runtime',
    ), true))
  }

  /**
   * When the wait for the answer to a hard abort ends: without a byte on the
   * connection, and in any case.
   * @param entry
   */
  private answerLimits(entry: RunEntry): { silent: number, late: number } {
    const at = entry.hardAbortedAt!
    return {
      silent: Math.max(at, this.lastReceived) + TERMINATE_GRACE_MS,
      late: at + ANSWER_LIMIT_MS,
    }
  }

  private nextRequestId = 0
  private nextRequestIdValue(): number {
    // Same discipline as run ids: wrap unsigned, skip any id still in
    // flight so a reply can never be matched to the wrong caller.
    do {
      this.nextRequestId = (this.nextRequestId + 1) >>> 0
    } while (this.requestWaiters.has(this.nextRequestId))
    return this.nextRequestId
  }

  /**
   * Write a frame whose reply echoes `requestId`. Rejects if the write
   * fails; `reply` rejects if the connection ends before the answer.
   * @param requestId the id the frame carries
   * @param frame the encoded request frame
   * @param expects the reply frame type
   */
  private async idRequest(requestId: number, frame: Buffer, expects: number): Promise<{ reply: Promise<Uint8Array> }> {
    const reply = new Promise<Uint8Array>((resolve, reject) => {
      this.requestWaiters.set(requestId, { expects, resolve, reject })
    })
    // A teardown can reject the waiter while the request write below is
    // still awaited — keep that window from surfacing as an unhandled
    // rejection (the caller's await still observes it).
    reply.catch(NOOP)
    try {
      await this.outbound.watch(this.outbound.writeLarge(frame))
    } catch (error) {
      this.requestWaiters.delete(requestId)
      throw error
    }
    return { reply }
  }

  async precompile(
    options: {
      id: string
      code: string
      filename?: string
      heap?: WireHeapLimits
      globals?: readonly GlobalDefPayload[]
      imports?: readonly ImportBindingPayload[]
    },
  ): Promise<{ reply: Uint8Array, hash: Buffer }> {
    if (this.disposed)
      throw new Error('runtime IPC client is disposed')

    const requestId = this.nextRequestIdValue()
    const { payload, hash } = encodePrecompilePayload({
      requestId,
      id: options.id,
      code: options.code,
      filename: options.filename,
      heap: options.heap,
      globals: options.globals,
      imports: options.imports,
    })
    const frame = encodeTsToRustFrame(TsToRustMessageTypes.Precompile, payload)
    const { reply } = await this.idRequest(requestId, frame, RustToTsMessageTypes.PrecompileResult)
    return { reply: await reply, hash }
  }

  /**
   * Request the runtime's capacity/usage snapshot. Empty request
   * payload; the reply is one `StatsResult` frame. Sent on the sandbox's
   * dedicated control connection so it never queues behind runs.
   */
  async stats(): Promise<RuntimeStatsPayload> {
    if (this.disposed)
      throw new Error('runtime IPC client is disposed')

    const payload = await this.controlRequest(
      encodeTsToRustFrame(TsToRustMessageTypes.Stats, new Uint8Array(0)),
      RustToTsMessageTypes.StatsResult,
    )
    return decodeStatsPayload(payload)
  }

  /**
   * Write a request answered by exactly one payload-only reply frame
   * (`Precompile` → `PrecompileResult`, `Stats` → `StatsResult`) and await
   * that reply through the router. Replies carry no correlation id, so the
   * router matches them FIFO per expected frame type — a reply nobody is
   * waiting on is a desync, the same contract the run path enforces.
   * @param frame the encoded request frame
   * @param expects the reply frame type
   */
  private async controlRequest(frame: Buffer, expects: number): Promise<Uint8Array> {
    let waiter!: ControlWaiter
    const reply = new Promise<Uint8Array>((resolve, reject) => {
      waiter = { expects, resolve, reject }
    })
    // A teardown can reject the waiter while the request write below is
    // still awaited — keep that window from surfacing as an unhandled
    // rejection (the caller's await still observes it).
    reply.catch(() => {})
    this.controlWaiters.push(waiter)
    try {
      await this.write(frame)
    } catch (error) {
      const at = this.controlWaiters.indexOf(waiter)
      if (at !== -1)
        this.controlWaiters.splice(at, 1)
      throw error
    }
    return reply
  }

  /**
   * What a disposal of the prefix has to wait for on this connection: calls
   * not answered yet that it could overtake.
   * @param prefixId the prefix's id
   * @param sameConnection the disposal goes out here, behind every request
   * written. Another connection has no order with this one, so there only
   * `Started` or the call's end proves that the runtime holds the prefix for it.
   */
  private callsAhead(prefixId: string, sameConnection: boolean): Promise<unknown>[] {
    const ahead: Promise<unknown>[] = []
    for (const entry of this.runs.values()) {
      if (entry.prefixId !== prefixId || entry.epilogue !== undefined)
        continue
      if (sameConnection) {
        if (entry.lane.holdsRequest)
          ahead.push(this.outbound.watch(entry.requestOut))
      } else if (!entry.announced) {
        this.outbound.watch(entry.requestOut)
        ahead.push(Promise.race([entry.settled, new Promise<void>((resolve) => {
          entry.onStarted = resolve
        })]))
      }
    }
    return ahead
  }

  /**
   * Drop a prefix, behind the calls of it already made. `true` once the
   * runtime answered that it is gone, `false` when this client or its
   * connection ended first; a failed write rejects.
   * @param prefixId the prefix's id
   * @param connections the sandbox's open connections, whose calls count too
   */
  async disposePrefix(prefixId: string, connections: readonly RuntimeIpcClient[] = [this]): Promise<boolean> {
    if (this.disposed)
      return false
    const ahead = connections.flatMap((client) => client.callsAhead(prefixId, client === this))
    if (ahead.length > 0) {
      // Nothing would end the wait anymore.
      if (!this.usable)
        return false
      let endWait = NOOP
      await new Promise<void>((resolve) => {
        endWait = resolve
        this.waitingDisposals.add(endWait)
        Promise.allSettled(ahead).then(() => resolve())
      })
      this.waitingDisposals.delete(endWait)
      if (!this.usable)
        return false
    }
    const requestId = this.nextRequestIdValue()
    const { reply } = await this.idRequest(
      requestId,
      encodeTsToRustFrame(TsToRustMessageTypes.DisposePrefix, encodeDisposePrefixPayload(requestId, prefixId)),
      RustToTsMessageTypes.DisposePrefixResult,
    )
    return reply.then(() => true, () => false)
  }

  async dispose(): Promise<void> {
    if (this.disposed) {
      return
    }

    this.disposed = true
    // `Close` tells the runtime this is an orderly close; a torn-down connection ends without it.
    if (!this.broken && !this.socket.destroyed)
      this.socket.write(encodeTsToRustFrame(TsToRustMessageTypes.Close, new Uint8Array(0)))
    this.socket.end()
    await new Promise<void>((resolve) => {
      if (this.socket.destroyed) {
        resolve()
        return
      }
      this.socket.once('close', () => resolve())
      this.socket.destroy()
    })
  }

  /**
   * Tear down the connection in response to an in-flight abort the runtime
   * did not answer, or to a bridge answer that could not be sent. Idempotent.
   * Marks the client `broken` (so the pool replaces it), closes the frame reader (which stops the router — it fails
   * every run and control request still in flight), and destroys the socket
   * (so the Rust session sees EOF and drops its isolates).
   * @param reason
   */
  private abortConnection(reason: Error): void {
    if (this.broken)
      return
    this.broken = true
    this.reader.close(reason)
    this.socket.destroy()
  }

  /**
   * The connection's frame router — the single consumer of the frame reader
   * for the connection's lifetime, started right after the handshake. Every
   * run-tagged frame is routed to its run's entry by the run id it leads
   * with; `Result`/`RunComplete` frames for a run id nothing here is waiting
   * on are the desync signal ({@link ProtocolDesyncError}), while late
   * `BridgeCall`/stream frames for an already-completed run are discarded the
   * way the runtime discards late `BridgeResponse`s.
   *
   * The loop ends only when the reader closes (peer EOF, socket error,
   * dispose, abort fallback) or a routing error is thrown (desync, a decode
   * throw on guest-controlled bytes that cannot be answered inline). Either
   * way the connection is done: framing or attribution is no longer
   * trustworthy, so everything in flight fails now rather than waiting on
   * frames that will never be delivered — and the connection never goes back
   * to the pool.
   */
  private routeFrames(): void {
    (async () => {
      try {
        for await (const frame of this.reader) {
          // Synchronous, so the steady-state per-frame cost is a switch and
          // a Map lookup, not a promise (the frame rate scales with
          // multiplexing), and no host handler holds up another run's frames;
          // only the reading of a result does.
          this.routeFrame(frame)
        }
      } catch (error) {
        this.broken = true
        // Whatever ended the connection already has its class; anything else is
        // bytes this side could not read.
        const failure = this.disposed || error instanceof ConnectionLostError || error instanceof ProtocolDesyncError
          ? error as Error
          : new ProtocolDesyncError(
              `unreadable frame: ${error instanceof Error ? error.message : String(error)}`,
              { cause: error },
            )
        this.reader.close(failure)
        this.socket.destroy()
        clearTimeout(this.answerTimer)
        this.unanswered.clear()
        for (const [, entry] of this.runs) {
          entry.detachAbort()
          entry.settle()
          // Nothing will pump these sources anymore. Grace-phase runs need
          // this here: their caller already resolved at the Result, so no
          // caller-side catch releases the registry, and an idle source
          // would keep its host ReadableStream locked forever.
          entry.streams?.releaseAll()
          // And nothing will deliver outbound chunks: error any consumer
          // still reading a streamed result body.
          entry.outStreams.failAll(failure)
          if (entry.epilogue !== undefined) {
            // The run's value was already delivered; the caller synthesizes a
            // truncated waitUntil report from `undefined`.
            entry.epilogue(undefined)
          } else {
            entry.reject(failure)
          }
        }
        this.runs.clear()
        this.graceRuns = 0
        this.outbound.close(failure)
        for (const endWait of this.waitingDisposals)
          endWait()
        for (const waiter of this.controlWaiters.splice(0))
          waiter.reject(failure)
        for (const [, waiter] of this.requestWaiters)
          waiter.reject(failure)
        this.requestWaiters.clear()
      }
    })()
  }

  /**
   * Dispatch one frame to its owner. Throws to end the connection (the
   * router's catch fails everything in flight).
   * @param frame
   */
  private routeFrame(frame: RustToTsFrame): void {
    switch (frame.messageType) {
      case RustToTsMessageTypes.Result:
        this.routeResult(frame.payload)
        return

      case RustToTsMessageTypes.RunComplete:
        this.routeRunComplete(frame.payload)
        return

      case RustToTsMessageTypes.Log:
        return

      case RustToTsMessageTypes.Started: {
        if (frame.payload.byteLength !== 4)
          throw new ProtocolDesyncError(`Started payload is ${frame.payload.byteLength} bytes, expected 4`)
        // Both frames lead with the run id, so the Result peek serves here too.
        const runId = peekRunCompletionRunId(frame.payload)!
        const entry = this.runs.get(runId)
        if (entry === undefined)
          throw new ProtocolDesyncError(`Started carries runId ${runId} but no run with that id is in flight on this connection`)
        entry.progress.started = true
        entry.announced = true
        entry.onStarted?.()
        return
      }

      case RustToTsMessageTypes.PrecompileResult:
      case RustToTsMessageTypes.DisposePrefixResult: {
        // Routed by the echoed requestId: replies can return out of request
        // order, so FIFO matching would cross-assign them between callers.
        const requestId = peekRequestId(frame.payload)
        const waiter = requestId === undefined
          ? undefined
          : this.requestWaiters.get(requestId)
        const [name, request] = frame.messageType === RustToTsMessageTypes.PrecompileResult
          ? ['PrecompileResult', 'precompile']
          : ['DisposePrefixResult', 'dispose']
        if (requestId === undefined || waiter === undefined || waiter.expects !== frame.messageType) {
          throw new ProtocolDesyncError(
            `${name} carries requestId ${requestId ?? '(truncated payload)'} `
            + `but no ${request} with that id is pending on this connection`,
          )
        }
        if (frame.messageType === RustToTsMessageTypes.DisposePrefixResult && frame.payload.byteLength !== 4)
          throw new ProtocolDesyncError(`DisposePrefixResult payload is ${frame.payload.byteLength} bytes, expected 4`)
        this.requestWaiters.delete(requestId)
        waiter.resolve(frame.payload)
        return
      }

      case RustToTsMessageTypes.StatsResult: {
        const waiter = this.controlWaiters[0]
        if (waiter === undefined || waiter.expects !== frame.messageType) {
          throw new ProtocolDesyncError(
            `unexpected frame type 0x${frame.messageType.toString(16).padStart(2, '0')} `
            + 'with no matching request pending on this connection',
          )
        }
        this.controlWaiters.shift()
        waiter.resolve(frame.payload)
        return
      }

      case RustToTsMessageTypes.BridgeCall: {
        const runId = peekBridgeCallRunId(frame.payload)
        if (runId === undefined) {
          throw new ProtocolDesyncError(
            'BridgeCall payload too short to carry a run id',
          )
        }
        const entry = this.runs.get(runId)
        // No owner: the run completed while the frame was in flight. Discard,
        // exactly as the runtime discards late BridgeResponses — the run is
        // gone on both sides, so nobody is parked on an answer.
        if (entry === undefined)
          return
        this.dispatchBridgeCallFrame(frame.payload, entry)
        return
      }

      case RustToTsMessageTypes.StreamChunk: {
        const chunk = decodeStreamChunkPayload(frame.payload)
        // Late frames for a completed run are discarded like BridgeCalls.
        this.runs.get(chunk.runId)?.outStreams.deliverChunk(chunk.streamId, chunk.data)
        return
      }

      case RustToTsMessageTypes.StreamEnd: {
        const end = decodeStreamEndPayload(frame.payload)
        this.runs.get(end.runId)?.outStreams.deliverEnd(end.streamId, end.error)
        return
      }

      case RustToTsMessageTypes.StreamPull: {
        const pull = decodeStreamPullPayload(frame.payload)
        const owner = this.streamOwner(pull.runId)
        if (owner === undefined)
          return
        const source = owner.streams.sources.get(pull.streamId)
        if (source === undefined)
          return
        source.credit += pull.credit
        this.pumpStream(owner.streams, owner.lane, pull.streamId)
        return
      }

      case RustToTsMessageTypes.StreamCancel: {
        const cancel = decodeStreamCancelPayload(frame.payload)
        const owner = this.streamOwner(cancel.runId)
        if (owner === undefined)
          return
        const source = owner.streams.sources.get(cancel.streamId)
        if (source === undefined)
          return
        source.done = true
        source.reader.cancel(cancel.reason).catch(() => {})
        owner.streams.sources.delete(cancel.streamId)
        return
      }

      default:
        // Only the types above are legal after the handshake. Anything else
        // means the two sides desynced — fail loudly rather than skipping the
        // frame and reading on past it.
        throw new ProtocolDesyncError(
          `unexpected frame type 0x${frame.messageType.toString(16).padStart(2, '0')}`,
        )
    }
  }

  /**
   * Route a `Result` frame: Rust echoes the `runId` of the payload it is
   * answering onto every completion path (`session.rs` →
   * `wire::encode_run_completion_payload`), so a `Result` for a run id nothing
   * here is waiting on is proof the two sides disagree about what this
   * connection is doing.
   * @param payload
   */
  private routeResult(payload: Uint8Array): void {
    // A completion can update the number of runs allowed; no poll is needed.
    this.onSlotAllowance?.(peekRunCompletionSlotAllowance(payload))
    const runId = peekRunCompletionRunId(payload)
    const entry = runId === undefined ? undefined : this.runs.get(runId)
    if (runId === undefined || entry === undefined || entry.epilogue !== undefined) {
      throw new ProtocolDesyncError(
        `Result frame carries runId ${runId ?? '(truncated payload)'} but no run `
        + 'with that id is awaiting a Result on this connection — the runtime is '
        + 'answering a run this client does not know',
      )
    }
    // The caller's limit holds as well when this side comes to the answer late.
    if (entry.hardAbortedAt !== undefined && !entry.givenUp && performance.now() - entry.hardAbortedAt >= TERMINATE_GRACE_MS)
      this.giveUp(entry)
    this.unanswered.delete(entry)
    try {
      entry.readResult?.({
        result: payload,
        outStreams: entry.outStreams,
        ...(entry.droppedCallIds && { droppedCallIds: entry.droppedCallIds }),
      })
    } catch (error) {
      throw new ProtocolDesyncError(`unreadable result: ${(error as Error).message}`, { cause: error })
    }
    // It holds the value, which background work must not keep.
    entry.readResult = undefined
    entry.detachAbort()
    entry.detachAbort = NOOP
    entry.settle()

    const flags = peekRunCompletionBackgroundFlags(payload)
    if (flags === 0) {
      // The run is over: release any body source still registered
      // (the runtime cancelled its side already).
      this.runs.delete(runId)
      entry.lane.end()
      entry.streams?.releaseAll()
      if (entry.givenUp)
        entry.outStreams.failAll(new Error('run was aborted'))
      entry.resolve({
        result: payload,
        graceWork: false,
        outStreams: entry.outStreams,
        ...(entry.droppedCallIds && { droppedCallIds: entry.droppedCallIds }),
      })
      return
    }

    // waitUntil: the value is delivered now (the caller's slot frees); the
    // run keeps going runtime-side. The entry stays in the routing table —
    // grace-time bridge and stream frames keep finding it by run id, beside
    // whatever other runs share the connection — until its RunComplete.
    let settleEpilogue!: (report: DecodedRunComplete | undefined) => void
    const epilogue = new Promise<DecodedRunComplete | undefined>((resolve) => {
      settleEpilogue = resolve
    })
    entry.epilogue = settleEpilogue
    this.graceRuns++
    // Nobody has the value, and the runtime was told to stop already.
    if (entry.givenUp)
      return

    // Aborting during the epilogue cancels the background work gracefully:
    // a Terminate frame truncates the grace phase runtime-side and the
    // RunComplete still arrives (status `truncated`). Soft and hard both
    // truncate; hard can additionally interrupt a grace turn mid-JS. No
    // teardown fallback for either — the caller already has their value,
    // and the grace wall bounds a runtime that cannot read the frame.
    const signal = entry.signal
    const hardAbortSignal = entry.hardAbortSignal
    const cancelGrace = (hard: boolean) => (): void => {
      this.write(
        encodeTsToRustFrame(
          TsToRustMessageTypes.Terminate,
          encodeTerminatePayload(runId, hard),
        ),
      ).catch(() => {
        // Socket already gone — the epilogue resolves through the router.
      })
      entry.lane.drop()
    }
    const cancelSoft = cancelGrace(false)
    const cancelHard = cancelGrace(true)
    if (hardAbortSignal?.aborted) {
      cancelHard()
    } else {
      if (signal?.aborted)
        cancelSoft()
      else
        signal?.addEventListener('abort', cancelSoft, { once: true })
      hardAbortSignal?.addEventListener('abort', cancelHard, { once: true })
      entry.detachAbort = () => {
        signal?.removeEventListener('abort', cancelSoft)
        hardAbortSignal?.removeEventListener('abort', cancelHard)
      }
    }

    entry.resolve({
      result: payload,
      epilogue,
      graceWork: (flags & 1) !== 0,
      outStreams: entry.outStreams,
      ...(entry.droppedCallIds && { droppedCallIds: entry.droppedCallIds }),
    })
  }

  /**
   * Route a `RunComplete` frame — the end of a run whose Result reported
   * pending `waitUntil` work. One for a run id without a pending epilogue is
   * the same desync signal as a stray `Result`.
   * @param payload
   */
  private routeRunComplete(payload: Uint8Array): void {
    // Both frames lead with the run id, so the Result peek serves here too.
    const runId = peekRunCompletionRunId(payload)
    const report = decodeRunCompletePayload(
      payload,
      runId === undefined ? undefined : this.runs.get(runId)?.droppedCallIds,
    )
    const entry = this.runs.get(report.runId)
    if (entry === undefined || entry.epilogue === undefined) {
      throw new ProtocolDesyncError(
        `RunComplete frame carries runId ${report.runId} but no run with that id `
        + 'is in its waitUntil grace phase on this connection',
      )
    }
    this.runs.delete(report.runId)
    this.graceRuns--
    entry.detachAbort()
    entry.lane.end()
    entry.streams?.releaseAll()
    // The runtime ends every outbound stream before its RunComplete; a
    // stream without an outcome here would hang its consumer — error it.
    entry.outStreams.failAll(new Error(
      '[@iso4/sandbox] the run completed before its body stream terminated',
    ))
    entry.epilogue(report)
  }

  /**
   * Resolve which run's stream registry a stream frame addresses. Stream ids
   * are per-run, so the run id is the only safe routing key: with several
   * runs in flight a match-by-stream-id fallback could credit or cancel the
   * wrong run's source. The production runtime tags every stream frame with
   * a real run id — run id 0 (the wire's "validation disabled" marker, used
   * only by the direct-fd mode) arriving here means the two sides disagree
   * about what this connection is doing, the same desync contract as a
   * stray Result.
   * @param runId the frame's run id
   */
  private streamOwner(
    runId: number,
  ): { streams: StreamSourceRegistry, lane: RunLane } | undefined {
    if (runId === 0) {
      throw new ProtocolDesyncError(
        'stream frame carries runId 0 — the runtime never leaves stream '
        + 'frames unattributed on a session connection',
      )
    }
    const entry = this.runs.get(runId)
    return entry?.streams === undefined ? undefined : { streams: entry.streams, lane: entry.lane }
  }

  /**
   * Start pumps for every stream registered since the last activation,
   * seeding each with the initial credit window. Called right after the
   * frame carrying the stream handles has been written.
   * @param streams the run's registry
   * @param lane the lane of the run the streams belong to
   */
  private activateStreams(streams: StreamSourceRegistry | undefined, lane: RunLane): void {
    if (streams === undefined)
      return
    for (const id of streams.takeNewIds()) {
      const source = streams.sources.get(id)
      if (source === undefined)
        continue
      source.credit = STREAM_CREDIT_WINDOW_BYTES
      this.pumpStream(streams, lane, id)
    }
  }

  /**
   * Pump one stream: send buffered probe chunks first, then pull the source,
   * staying inside the credit window and the per-chunk cap. Fire-and-forget;
   * re-entered by credit grants. Errors end the stream with a `StreamEnd`
   * carrying the message — the sandbox's pending read rejects catchably.
   * @param streams the run's registry
   * @param lane the run's lane
   * @param streamId the stream to pump
   */
  private pumpStream(streams: StreamSourceRegistry, lane: RunLane, streamId: number): void {
    const source = streams.sources.get(streamId)
    if (source === undefined || source.pumping || source.done)
      return
    source.pumping = true;
    (async () => {
      try {
        while (source.credit > 0 && !source.done) {
          let chunk = source.prefix.shift()
          if (chunk === undefined) {
            const { done, value } = await source.reader.read()
            if (done) {
              source.done = true
              streams.sources.delete(streamId)
              await lane.send(
                TsToRustMessageTypes.StreamEnd,
                encodeStreamEndPayload(lane.runId, streamId),
              )
              return
            }
            chunk = value
          }
          // Respect both the per-chunk cap and the remaining credit; the
          // remainder goes back to the front of the prefix queue.
          const limit = Math.min(STREAM_CHUNK_MAX_BYTES, source.credit)
          if (chunk.byteLength > limit) {
            source.prefix.unshift(chunk.subarray(limit))
            chunk = chunk.subarray(0, limit)
          }
          source.credit -= chunk.byteLength
          await lane.send(
            TsToRustMessageTypes.StreamChunk,
            encodeStreamChunkPayload(lane.runId, streamId, chunk),
          )
        }
      } catch (error) {
        source.done = true
        source.reader.cancel().catch(() => {})
        streams.sources.delete(streamId)
        await lane.send(
          TsToRustMessageTypes.StreamEnd,
          encodeStreamEndPayload(
            lane.runId,
            streamId,
            error instanceof Error ? error.message : String(error),
          ),
        ).catch(() => {})
      } finally {
        source.pumping = false
      }
    })()
  }

  /**
   * Handle one `BridgeCall` frame: decode, dispatch to the owning run's
   * handler (fire-and-forget), and answer decode/dispatch failures inline.
   *
   * Dispatches are fire-and-forget — the router does NOT await the handler,
   * so it continues routing frames immediately. When the Rust side fires a
   * wall timeout it sends a `Result` frame; the router delivers it without
   * waiting for the handler. The handler promise is then **orphaned**: any
   * in-flight I/O or timers continue to completion, and Rust silently ignores
   * any late `BridgeResponse` that arrives after the run has completed (see
   * session.rs).
   * @param payload the frame payload
   * @param entry the owning run's routing entry
   */
  private dispatchBridgeCallFrame(
    payload: Uint8Array,
    entry: RunEntry,
  ): void {
    const { dispatcher, streams, lane } = entry
    // The run is already gone: its answer can never be delivered, so do not
    // run host code for it. Handlers already in flight finish on their own.
    if (entry.signal?.aborted || entry.hardAbortSignal?.aborted) {
      const callId = peekBridgeCallId(payload)
      if (callId !== undefined)
        (entry.droppedCallIds ??= new Set()).add(callId)
      return
    }
    // Guest-controlled bytes. A host type the sandbox accepted but this
    // Node refuses to reconstruct (a URL carrying credentials, say)
    // throws here, and the peer is parked waiting for our response — so
    // answer the call with the error instead of letting it escape and
    // cost the connection. `callId` is read before the value blob, so it
    // survives a failure in the blob itself; only a payload too damaged
    // to yield one falls through to the router's teardown.
    let call: ReturnType<typeof decodeBridgeCallPayload>
    try {
      call = decodeBridgeCallPayload(payload)
    } catch (error) {
      const callId = peekBridgeCallId(payload)
      if (callId === undefined)
        throw error
      lane.send(
        TsToRustMessageTypes.BridgeResponse,
        encodeBridgeResponsePayload(
          lane.runId,
          callId,
          false,
          undefined,
          {
            name: 'TypeError',
            message: `host could not decode bridge call arguments: ${
              error instanceof Error ? error.message : String(error)
            }`,
          },
        ),
      ).catch(NOOP) // the socket is gone, and its own events end the connection
      return
    }

    if (dispatcher === undefined) {
      // No handler — answer with an error.
      lane.send(
        TsToRustMessageTypes.BridgeResponse,
        encodeBridgeResponsePayload(
          call.runId,
          call.callId,
          false,
          undefined,
          { name: 'Error', message: 'no bridge dispatcher configured' },
        ),
      ).catch(NOOP)
    } else {
      // Fire-and-forget the handler.
      // Do NOT await it — the router reads the next frame immediately.
      // When the handler settles the response is written back.
      // If the run timed out by then, Rust ignores the late frame.
      // Responses echo the frame's own run id — the demux routes by it.
      const { runId: frameRunId, callId } = call
      dispatcher(call.target, call.args).then(
        async (value) => {
          // serializeHostValue throws for the handful of types V8 refuses
          // to clone (function, symbol, promise, WeakMap, proxy). Catch
          // and send an error response so the sandbox receives
          // ERR_HOST_BRIDGE rather than hanging.
          //
          // The async variant is used here because a handler may return a
          // Request/Response — a `fetch` handler returning the real thing
          // rather than a plain object — and draining its body is async.
          let encoded: Uint8Array
          try {
            encoded = await serializeHostValue(value, this.brandKey, streams)
          } catch (e) {
            return lane.send(
              TsToRustMessageTypes.BridgeResponse,
              encodeBridgeResponsePayload(
                frameRunId,
                callId,
                false,
                undefined,
                {
                  name: 'Error',
                  message: e instanceof Error ? e.message : String(e),
                },
              ),
            )
          }
          await lane.send(
            TsToRustMessageTypes.BridgeResponse,
            encodeBridgeResponsePayload(frameRunId, callId, true, encoded),
          )
          if (this.runs.get(frameRunId) === entry && !lane.silent && !entry.givenUp) {
            // The response carrying stream handles is on the wire; start
            // their pumps.
            this.activateStreams(streams, lane)
          } else {
            // The run completed while this handler was in flight: its
            // registry was already released at the final frame, so anything
            // the serialization above just registered would sit locked
            // forever — the runtime discards the late response, and nothing
            // will ever pump or cancel the source. Release it now. The same
            // holds for an answer dropped with an aborted run.
            streams?.releaseAll()
          }
        },
        (err: unknown) => lane.send(
          TsToRustMessageTypes.BridgeResponse,
          encodeBridgeResponsePayload(
            frameRunId,
            callId,
            false,
            undefined,
            bridgeErrorPayloadFromUnknown(err),
          ),
        ),
      ).catch(async (err: unknown) => {
        // Encoding or writing the response itself failed — most reachably
        // `encodeFrame`'s 64 MiB ceiling on a large handler return value.
        // Nothing was written, so the sandbox's awaited bridge promise
        // never settles and the run hangs until the wall deadline. Answer
        // with the failure instead: a small payload where the original was not.
        //
        // Safe to send late. This handler is orphaned when the run
        // completes without it, and Rust discards responses for callIds it
        // no longer knows.
        try {
          await lane.send(
            TsToRustMessageTypes.BridgeResponse,
            encodeBridgeResponsePayload(
              frameRunId,
              callId,
              false,
              undefined,
              bridgeErrorPayloadFromUnknown(err),
            ),
          )
        } catch (lost) {
          // The connection cannot even carry the failure. Tear it down so
          // the run fails fast instead of waiting out the wall clock — but
          // only while the run is still routing here: by now it may have
          // completed and the connection be serving someone else, and
          // killing a healthy connection under a different caller would
          // turn this into the very cross-run fault this branch closes.
          if (this.runs.get(frameRunId) === entry)
            this.abortConnection(lost as Error)
        }
      })
    }
  }

  /**
   * A failed write's error, classed by who ended the connection. Frames the
   * peer sent may still be unread. After `dispose()` an error of our own side stays as it is.
   * @param error what the socket reported
   */
  private lossOf(error: SocketError): Error {
    // A write behind the first failure only says the socket is destroyed.
    const errored = this.socket.errored as SocketError | null
    const lost = this.peerEnded || PEER_LOST_CODES.has(error.code) || PEER_LOST_CODES.has(errored?.code)
    if (lost)
      return new PeerLostError(error, false)
    return this.disposed ? error : new ConnectionLostError(error)
  }

  private write(frame: Buffer): Promise<void> {
    return this.outbound.write(frame)
  }
}

/**
 * Build a dispatcher over the two per-run handler maps: globals by
 * `exportName`, host-import function leaves by `(specifier, leaf path)` —
 * the runtime resolves import handle IDs before the frame is sent, so both
 * lookups are plain name-addressed.
 *
 * Returns `undefined` when both maps are empty so the router short-circuits to
 * an "unconfigured bridge" error response.
 * @param globals
 * @param imports
 */
function makeDispatcher(
  globals: Record<string, HostExportFunction>,
  imports?: ImportHandlerMap,
): BridgeCallDispatcher | undefined {
  if (Object.keys(globals).length === 0 && (imports === undefined || imports.size === 0))
    return undefined
  return async (target, args) => {
    if (target.targetKind === 1) {
      const handler = imports?.get(target.key)
      if (handler === undefined) {
        const { specifier, path } = decodeImportKey(target.key)
        throw new Error(`no handler configured for host import '${specifier}'.${path.join('.')}`)
      }
      return handler(...(args as any[]))
    }
    const handler = globals[target.exportName]
    if (handler === undefined)
      throw new Error(`no handler configured for bridge global '${target.exportName}'`)
    return handler(...(args as any[]))
  }
}

function connectSocket(socketPath: string): Promise<Socket> {
  return new Promise((resolve, reject) => {
    const socket = createConnection(socketPath)

    const fail = (error: SocketError): void => {
      reject(PEER_LOST_CODES.has(error.code) ? new PeerLostError(error, false) : new ConnectionLostError(error))
    }
    socket.once('connect', () => {
      socket.off('error', fail)
      resolve(socket)
    })
    socket.once('error', fail)
  })
}
