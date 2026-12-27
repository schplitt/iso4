/**
 * The sandbox's one process across crashes: which one runs now, who waits for
 * the next, and why there is none.
 */

import type { RuntimeIpcClient } from './client'
import type { RuntimeStatsPayload, SupervisorEvent } from './ipc'
import type { CallWait, Connections } from './pool'
import type { StartOptions } from './supervisor'
import { ConnectionLostError, HandshakeError, PeerLostError, RunAbortedError } from './client'
import { VERSION } from './ipc'
import { untilAborted } from './pool'
import { RuntimeProcess, endText } from './runtime-process'
import { ProcessUnavailableError, Supervision } from './supervisor'

/**
 * How long a call waits while repeated crashes hold up the next process.
 */
const HELD_UP_WAIT_MS = 10_000

/**
 * One call's wait for a process, from {@link ProcessKeeper.withCallWait}.
 */
class ProcessWait implements CallWait {
  error: Error | undefined
  /**
   * When the call gives up, by `performance.now()`, and how the process before
   * ended. Set once, the first time repeated crashes hold the call up.
   */
  limit: { at: number, text: string } | undefined
  timer: ReturnType<typeof setTimeout> | undefined
  private readonly begin: (wait: ProcessWait) => void
  private controller: AbortController | undefined

  /**
   * @param begin called when the call starts to wait
   */
  constructor(begin: (wait: ProcessWait) => void) {
    this.begin = begin
  }

  get signal(): AbortSignal {
    if (this.controller === undefined) {
      this.controller = new AbortController()
      this.begin(this)
    }
    return this.controller.signal
  }

  giveUp(error: Error): void {
    this.error = error
    this.controller?.abort(error)
  }
}

/**
 * Opens a connection to a process.
 */
export type ConnectToProcess = (process: RuntimeProcess) => Promise<RuntimeIpcClient>

export class ProcessKeeper implements Connections {
  private readonly supervision: Supervision
  private readonly connect: ConnectToProcess
  private readonly onNext: () => void
  private current: RuntimeProcess | undefined
  /**
   * The one before it, if that one ends on purpose and is not gone yet.
   */
  private leaving: RuntimeProcess | undefined
  /**
   * Why there is no process, if none can be started right now. Without it a
   * missing one is on its way, and callers wait.
   */
  private failure: Error | undefined
  /**
   * How the last process ended, while the next one waits for its start because
   * crashes repeat.
   */
  private heldUp: string | undefined
  /**
   * Repeated crashes have held up the next process since the last one was
   * there, also if by now something else does. Only then a call's time counts.
   */
  private crashHeld = false
  private disposed = false
  /**
   * Resolved, and replaced, whenever one of those above changes.
   */
  private change = Promise.withResolvers<void>()
  /**
   * Of the calls that had to wait and are not over yet.
   */
  private readonly waits = new Set<ProcessWait>()
  /**
   * The process of each connection handed out.
   */
  private readonly owners = new WeakMap<object, RuntimeProcess>()

  /**
   * @param options
   * @param share whether to use one process with the rest of the app
   * @param connect
   * @param onNext a new process took the place of one that is gone
   */
  constructor(options: StartOptions, share: boolean, connect: ConnectToProcess, onNext: () => void) {
    this.connect = connect
    this.onNext = onNext
    this.supervision = new Supervision(options, share, {
      onEvent: (event) => this.follow(event),
      onFailure: (error, final) => {
        if (final)
          this.takeBack()
        if (this.current === undefined)
          this.changed(undefined, error)
        // Nobody will see its end.
        if (final)
          this.leaving?.endWaits()
      },
      onOtherSecret: () => this.takeBack(),
    })
  }

  /**
   * No run goes to the process any more; what follows says what became of it.
   */
  private takeBack(): void {
    if (this.current === undefined)
      return
    this.leaving = this.current
    this.changed(undefined, undefined)
  }

  /**
   * The settings that count for all who use the process, once it has started.
   */
  get running(): Supervision['running'] {
    return this.supervision.running
  }

  /**
   * Start the first process. Rejects if it cannot be started or reached.
   */
  async start(): Promise<void> {
    await this.supervision.start()
    try {
      // `stats()` keeps this connection, and its handshake finds a V8 format
      // mismatch now instead of at the first run.
      await (await this.next()).openStats()
    } catch (error) {
      await this.dispose()
      throw error instanceof ConnectionLostError
        ? new ProcessUnavailableError(`cannot connect to the V8 process: ${error.message}`, error)
        : error
    }
  }

  private follow(event: SupervisorEvent): void {
    if (this.disposed)
      return
    const old = this.current ?? this.leaving
    if (event.type === 'unavailable') {
      // The process may still run even so.
      if (this.current === undefined)
        this.changed(undefined, new ProcessUnavailableError(`the V8 process cannot be started: ${event.text}`, undefined, event.noMemory))
      return
    }
    // The next supervisor took it over. The id alone does not tell: it starts
    // again in a new directory.
    if (event.type === 'ready' && event.pid === old?.pid && event.socket === old.socket && old.dir === this.supervision.dir) {
      // It knows another secret than its members do now: the next one will not.
      if (old.token !== this.supervision.secret && !old.kill())
        this.changed(undefined, new ProcessUnavailableError('the V8 process is of an earlier backend and cannot be ended'))
      return
    }
    this.leaving = undefined
    // A failed start in a new directory can have the same id.
    const same = event.id === old?.id && old.dir === this.supervision.dir
    // A later id is proof that every earlier process is gone.
    old?.ended(event.type === 'gone' && same ? endText(event) : 'its end was not seen')
    if (event.type === 'ready') {
      // If only its directory is gone, it still runs, with the old secret.
      if (old !== undefined && old.token !== this.supervision.secret)
        old.leave().catch(() => {})
      this.changed(new RuntimeProcess(event, this.connect, this.supervision), undefined)
      this.onNext()
    } else {
      const crashed = event.wasReady || same
      this.changed(undefined, crashed ? undefined : startError(event), crashed && event.retryMs > 0 ? event.text : undefined)
    }
  }

  private changed(current: RuntimeProcess | undefined, failure: Error | undefined, heldUp?: string): void {
    // A process that comes too late is not for the calls whose time is over,
    // also if their timer is late.
    this.lookAtWaits()
    this.current = current
    this.failure = failure
    this.heldUp = heldUp
    this.crashHeld = current === undefined && (this.crashHeld || heldUp !== undefined)
    this.lookAtWaits()
    this.change.resolve()
    this.change = Promise.withResolvers()
  }

  private lookAtWaits(): void {
    for (const wait of this.waits)
      this.lookAt(wait)
  }

  /**
   * Ends the wait if its time is over while crashes hold up the next process.
   * With a process the call waits for its turn only, and after one that ended
   * on purpose for the next.
   * @param wait
   */
  private lookAt(wait: ProcessWait): void {
    clearTimeout(wait.timer)
    if (this.disposed || wait.error !== undefined)
      return
    if (this.heldUp !== undefined)
      wait.limit ??= { at: performance.now() + HELD_UP_WAIT_MS, text: this.heldUp }
    if (wait.limit === undefined || !this.crashHeld)
      return
    const left = wait.limit.at - performance.now()
    if (left > 0)
      wait.timer = setTimeout(() => this.lookAt(wait), left)
    else
      wait.giveUp(this.failure ?? new ProcessUnavailableError(`the V8 process cannot be started: ${wait.limit.text}`))
  }

  /**
   * Runs `call` with a wait for a process that ends
   * {@link HELD_UP_WAIT_MS} after repeated crashes first held it up.
   * @param call
   */
  async withCallWait<T>(call: (wait: CallWait) => Promise<T>): Promise<T> {
    const wait = new ProcessWait(() => {
      this.waits.add(wait)
      this.lookAt(wait)
    })
    try {
      return await call(wait)
    } finally {
      clearTimeout(wait.timer)
      this.waits.delete(wait)
    }
  }

  /**
   * The process that runs now, if one does.
   */
  get process(): RuntimeProcess | undefined {
    return this.current
  }

  /**
   * The process of a connection this handed out.
   * @param connection
   */
  ownerOf(connection: object): RuntimeProcess | undefined {
    return this.owners.get(connection)
  }

  /**
   * The process, waiting for the next one after a crash. Rejects at once
   * while none can be started.
   * @param signal
   * @param hardAbortSignal
   */
  private async next(signal?: AbortSignal, hardAbortSignal?: AbortSignal): Promise<RuntimeProcess> {
    for (;;) {
      if (this.disposed)
        throw new Error('runtime is disposed')
      if (this.current !== undefined)
        return this.current
      if (this.failure !== undefined)
        throw this.failure
      await untilAborted(this.change.promise, signal, hardAbortSignal)
    }
  }

  /**
   * The process refused a run because it ends on purpose: the next runs wait
   * for the one after it.
   * @param connection the one the refusal came on
   */
  leave(connection: object): void {
    const process = this.ownerOf(connection)
    if (process === undefined || process !== this.current)
      return
    this.leaving = process
    this.changed(undefined, undefined)
    process.leave().catch(() => {})
  }

  get openConnections(): number {
    return this.current?.connections.openConnections ?? 0
  }

  tryAcquire(): RuntimeIpcClient | undefined {
    if (this.disposed)
      throw new Error('runtime is disposed')
    const client = this.current?.connections.tryAcquire()
    if (client !== undefined)
      this.owners.set(client, this.current!)
    return client
  }

  /**
   * A place on a connection. If the process is gone, or goes while the
   * connection is opened, the caller gets one to the next process: nothing of
   * its run was sent.
   * @param signal
   * @param hardAbortSignal
   */
  async openOrWait(signal?: AbortSignal, hardAbortSignal?: AbortSignal): Promise<RuntimeIpcClient> {
    for (;;) {
      const process = await this.next(signal, hardAbortSignal)
      try {
        const { connections } = process
        const client = connections.tryAcquire() ?? await untilAborted(connections.openOrWait(), signal, hardAbortSignal)
        if (process !== this.current)
          continue
        this.owners.set(client, process)
        return client
      } catch (error) {
        if (error instanceof RunAbortedError)
          throw error
        // It hung up on a new connection: it may be ending on purpose, and
        // then exits once it has no connection left.
        const ending = error instanceof PeerLostError
        if (ending)
          process.leaveStats().catch(() => {})
        if (!await untilAborted(process.exitedAfterLoss(error as Error, ending), signal, hardAbortSignal))
          throw error
      }
    }
  }

  /**
   * What the process reports; it only reads, so a crash in between moves it
   * to the next process.
   */
  async stats(): Promise<RuntimeStatsPayload> {
    for (;;) {
      const process = await this.next()
      try {
        return await process.stats()
      } catch (error) {
        const lost = error instanceof ConnectionLostError || error instanceof HandshakeError
        if (!lost || !await process.exitedAfterLoss(error))
          throw error
      }
    }
  }

  /**
   * End everything that waits for a process, and the process itself if nobody
   * else uses it.
   */
  async dispose(): Promise<void> {
    this.disposed = true
    this.change.resolve()
    const process = this.current ?? this.leaving
    process?.endWaits()
    await process?.connections.dispose()
    await this.supervision.stop(() => process?.kill())
    await process?.closeStats()
  }
}

/**
 * Why a process that was started never became ready.
 * @param event
 */
function startError(event: Extract<SupervisorEvent, { type: 'gone' }>): Error {
  if (event.otherVersion) {
    return new HandshakeError(
      `version mismatch: @iso4/sandbox is ${VERSION}, the iso4-v8 binary is of another version (${event.text}). `
      + 'Install @iso4/sandbox and @iso4/v8-* at the same version.',
      'ERR_VERSION_MISMATCH',
    )
  }
  return new ProcessUnavailableError(event.exit === undefined
    ? `the V8 process cannot be started: ${event.text}`
    : `the V8 process exited before its socket appeared (${endText(event)}). `
      + 'Its own diagnostics are on the stderr of the process that started the backend.', undefined, event.noMemory)
}
