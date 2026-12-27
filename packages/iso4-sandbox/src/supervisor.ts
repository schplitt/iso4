/**
 * The program that keeps the sandbox process (DESIGN.md §17): starting it, and
 * what it reports over its control socket (docs/protocol.md §9).
 */

import type { ChildProcess } from 'node:child_process'
import type { Socket } from 'node:net'
import { Buffer } from 'node:buffer'
import { spawn } from 'node:child_process'
import { createConnection } from 'node:net'
import { tmpdir } from 'node:os'
import { resolve as resolvePath } from 'node:path'
import process from 'node:process'
import { isMainThread } from 'node:worker_threads'
import { HandshakeError } from './client'
import { FrameReader, VERSION, decodeJoinAnswer, decodeSupervisorEvent, encodeJoin } from './ipc'
import type { JoinAnswer, JoinSettings, RefusedSetting, SupervisorEvent } from './ipc'
import { PoolDir, goesByDescriptor } from './pool-dir'
import { isGone } from './runtime-process'

// The only host environment the program and its process get; `*` matches by prefix.
const CHILD_ENV = ['TZ', 'LANG', 'RUST_BACKTRACE', 'LC_*', 'ISO4_*']

/**
 * How long the program may take to open its control socket.
 */
const START_WAIT_MS = 10_000

/**
 * How long a program that took the connection may take to answer the join.
 */
const WELCOME_WAIT_MS = 10_000

/**
 * How long a host starts over that meets a supervisor which is just ending or
 * beginning. An end may take 5 s.
 */
const JOIN_WAIT_MS = 15_000

/**
 * After so many programs that said `ready` and were gone at once, it fails.
 */
const MAX_LOST_STARTS = 3

/**
 * How long {@link Supervisor.leave} waits for the proof that all is gone.
 * A program that follows a dead one waits up to 10 s for other members. Killing a
 * process and reaping it may take it 5 s more.
 */
const LEAVE_WAIT_MS = 16_000

/**
 * A supervisor that has neither answered nor ended by then is only slow.
 */
const ALIVE_WAIT_MS = 1_000

/**
 * A supervisor that ends removes its directory this soon after its socket.
 */
const END_WAIT_MS = 1_000

/**
 * A dead supervisor is replaced at once; the tries after one that failed wait
 * this long, doubling up to the maximum.
 */
const RETRY_FIRST_MS = 250
const RETRY_MAX_MS = 30_000

export interface StartOptions {
  /**
   * The program itself.
   */
  path: string
  /**
   * The sandbox program it starts.
   */
  binaryPath: string
  warmBudgetBytes: number
  hostReserveBytes: number
  /**
   * `false` starts the sandbox process without its OS sandbox (DESIGN.md §1.2).
   */
  osSandbox?: boolean
  /**
   * Those of the settings above that the caller set by hand.
   */
  explicit?: JoinSettings
  /**
   * The app's main process, from an earlier `Welcome`. Without it, it is this one.
   */
  main?: { pid: number, start: bigint }
}

export interface SupervisorOptions extends StartOptions {
  dir: PoolDir
}

/**
 * There is no sandbox process, or none that can be reached.
 */
export class ProcessUnavailableError extends Error {
  readonly code: 'ERR_CHILD_UNREACHABLE' | 'ERR_CAPACITY_MEMORY'
  /**
   * The message without the package's name in front.
   */
  readonly reason: string

  constructor(reason: string, cause?: unknown, noMemory: boolean = (cause as { code?: string } | undefined)?.code === 'ENOMEM') {
    super(`[@iso4/sandbox] ${reason}`, cause === undefined ? undefined : { cause })
    this.code = noMemory ? 'ERR_CAPACITY_MEMORY' : 'ERR_CHILD_UNREACHABLE'
    this.reason = reason
  }
}

/**
 * The running supervisor goes by another value.
 */
export class RefusedError extends ProcessUnavailableError {
  readonly setting: RefusedSetting
  readonly running: string

  constructor(setting: RefusedSetting, running: string) {
    super(`the running iso4-supervisor program has another ${setting}: ${running}`)
    this.setting = setting
    this.running = running
  }
}

interface Launched {
  version: string
  answer: 'ready' | 'running' | 'unclear'
  /**
   * The further lines, by name.
   */
  named: Partial<Record<string, string>>
}

/**
 * Start the program and wait until it says what became of it.
 * @param options
 * @param place the arguments that say which directory it takes
 * @param cwd
 */
async function launch(options: StartOptions, place: string[], cwd?: string): Promise<Launched> {
  const proc = spawn(options.path, [
    ...place,
    '--binary',
    options.binaryPath,
    '--node-pid',
    String(process.pid),
    '--warm-budget-bytes',
    String(options.warmBudgetBytes),
    '--host-reserve-bytes',
    String(options.hostReserveBytes),
  ], {
    cwd,
    // stderr carries the [iso4-pool] and [iso4-v8] lines.
    stdio: ['ignore', 'pipe', 'inherit'],
    env: {
      ...Object.fromEntries(Object.entries(process.env).filter(([name]) =>
        CHILD_ENV.some((entry) => entry.endsWith('*') ? name.startsWith(entry.slice(0, -1)) : name === entry))),
      // That of this sandbox, whatever the variable says by now.
      ISO4_NO_OS_SANDBOX: options.osSandbox === false ? '1' : undefined,
    },
  })
  const [version = '', answer, ...rest] = (await startLines(proc, options.path)).split('\n')
  // It stays this process's child only if this one is process 1.
  proc.unref()
  if (answer === 'other' && version === VERSION)
    throw backendMismatch(rest[0]?.replace(/^version /, '') ?? 'unknown')
  if (answer === 'ready' || answer === 'running' || answer === 'unclear') {
    const named = Object.fromEntries(rest.map((line) => [line.split(' ', 1)[0], line.slice(line.indexOf(' ') + 1)]))
    return { version, answer, named }
  }
  if (version !== VERSION && version !== '' && answer !== undefined)
    throw versionMismatch(version)
  throw new ProcessUnavailableError(`the iso4-supervisor program did not start: ${
    answer?.replace(/^error: /, '') || 'it ended without saying why'} (${options.path})`)
}

/**
 * What only this host knows about the app it belongs to.
 */
function hostFacts(): string[] {
  const script = process.argv[1]
  return [
    ...!isMainThread
      ? ['--thread']
      : script ? ['--script', script, ...process.connected ? ['--connected'] : []] : ['--no-script'],
    ...process.execArgv.flatMap((arg) => ['--exec-arg', arg]),
  ]
}

function versionMismatch(version: string): HandshakeError {
  return new HandshakeError(
    `version mismatch: @iso4/sandbox is ${VERSION}, the iso4-supervisor program is ${version}. `
    + 'Install @iso4/sandbox and @iso4/v8-* at the same version.',
    'ERR_VERSION_MISMATCH',
  )
}

function backendMismatch(version: string): HandshakeError {
  return new HandshakeError(
    `version mismatch: @iso4/sandbox is ${VERSION}, the running backend of this app is ${version}. `
    + 'All sandboxes of one app need the same version.',
    'ERR_VERSION_MISMATCH',
  )
}

/**
 * `work`, but no longer than this.
 * @param work
 * @param ms
 */
async function within(work: Promise<void>, ms: number): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined
  await Promise.race([
    work,
    new Promise<void>((resolve) => {
      timer = setTimeout(resolve, ms)
    }),
  ])
  clearTimeout(timer)
}

/**
 * All the program writes to stdout. The program closes it once it runs, and
 * unlike the first process's exit that also comes when that one goes on.
 * @param proc
 * @param path
 */
function startLines(proc: ChildProcess, path: string): Promise<string> {
  return new Promise((resolve, reject) => {
    let text = ''
    const stdout = proc.stdout!
    const timer = setTimeout(() => {
      proc.kill('SIGKILL')
      stdout.destroy()
      reject(new ProcessUnavailableError(`the iso4-supervisor program did not start within ${START_WAIT_MS} ms (${path})`))
    }, START_WAIT_MS)
    proc.once('error', (error) => {
      clearTimeout(timer)
      reject(new ProcessUnavailableError(`the iso4-supervisor program cannot be started: ${error.message}`, error))
    })
    stdout.setEncoding('utf8')
    stdout.on('data', (chunk: string) => {
      text += chunk
    })
    stdout.once('close', () => {
      clearTimeout(timer)
      resolve(text)
    })
  })
}

function openControl(dir: PoolDir): Promise<Socket> {
  return new Promise((resolve, reject) => {
    // Half open: `leave()` ends this side and waits for the other.
    const opening = createConnection({ path: dir.at('ctl.sock'), allowHalfOpen: true })
    opening.once('error', (error) =>
      reject(new ProcessUnavailableError(`cannot connect to the iso4-supervisor program: ${error.message}`, error)))
    opening.once('connect', () => resolve(opening))
  })
}

type Welcome = Extract<JoinAnswer, { type: 'welcome' }>

/**
 * What a supervisor says, in order.
 */
interface Listener {
  onWelcome: (welcome: Welcome, dir: PoolDir) => void
  onEvent: (event: SupervisorEvent) => void
}

/**
 * A membership: a connection to a running program. The program ends its
 * process, and itself, once the last one is closed.
 */
export class Supervisor {
  /**
   * Resolves once the connection has ended and every event was handed over.
   */
  readonly closed: Promise<void>
  /**
   * Rejects if the program refuses this host, closes without an answer or
   * gives none in {@link WELCOME_WAIT_MS}.
   */
  private readonly welcomed: Promise<void>
  private silent = false
  private readonly socket: Socket

  private constructor(socket: Socket, dir: PoolDir, secret: Uint8Array | undefined, explicit: JoinSettings | undefined, listener: Listener) {
    this.socket = socket
    const answered = Promise.withResolvers<void>()
    this.welcomed = answered.promise
    const timer = setTimeout(() => {
      this.silent = true
      answered.reject(new ProcessUnavailableError(`the iso4-supervisor program did not answer within ${WELCOME_WAIT_MS} ms`))
      socket.destroy()
    }, WELCOME_WAIT_MS)
    const reader = new FrameReader()
    socket.on('data', (chunk) => reader.push(chunk))
    // Its close follows.
    socket.on('error', () => {})
    socket.once('end', () => socket.end())
    socket.once('close', () => reader.close())
    this.closed = (async () => {
      try {
        const first = await reader.readFrame()
        clearTimeout(timer)
        listener.onWelcome(welcomeIn(decodeJoinAnswer(first.messageType, first.payload)), dir)
        answered.resolve()
        for (;;) {
          const frame = await reader.readFrame()
          listener.onEvent(decodeSupervisorEvent(frame.messageType, frame.payload))
        }
      } catch (error) {
        clearTimeout(timer)
        // The end, or bytes that are no message: both end the connection.
        socket.destroy()
        answered.reject(error instanceof HandshakeError || error instanceof ProcessUnavailableError
          ? error
          : new ProcessUnavailableError('the iso4-supervisor program ended before it answered', error))
      }
    })()
    socket.write(encodeJoin(dir.app, secret, explicit))
  }

  /**
   * Start the program in this directory and join the one that has it then.
   * @param options
   * @param secret the one of an earlier supervisor
   * @param listener
   */
  static async start(options: SupervisorOptions, secret: Uint8Array | undefined, listener: Listener): Promise<Supervisor> {
    const { dir, main } = options
    const place = [
      '--dir',
      dir.path,
      // It starts in the open directory, and the path is only a name.
      ...dir.byDescriptor ? ['--by-descriptor'] : [],
      '--app',
      dir.app,
      ...main === undefined ? [] : ['--main-pid', String(main.pid), '--main-start', String(main.start)],
    ]
    return (await Supervisor.enter(
      options,
      () => launch(options, place, dir.byDescriptor ? dir.at('.') : undefined),
      () => dir,
      secret,
      listener,
    ))!
  }

  /**
   * Join the backend of this host's app, or begin it. `undefined` if nothing
   * may be shared.
   * @param options
   * @param secret the one of an earlier supervisor
   * @param listener
   */
  static async share(options: StartOptions, secret: Uint8Array | undefined, listener: Listener): Promise<Supervisor | undefined> {
    const base = resolvePath(tmpdir())
    const byDescriptor = goesByDescriptor(base)
    let dir: PoolDir | undefined
    try {
      const supervisor = await Supervisor.enter(
        options,
        () => launch(options, ['--shared-in', base, ...byDescriptor ? ['--by-descriptor'] : [], ...hostFacts()]),
        ({ named }) => {
          dir?.close()
          dir = undefined
          if (named['dir'] === undefined || named['app'] === undefined)
            throw new ProcessUnavailableError(`the iso4-supervisor program names no directory (${options.path})`)
          try {
            dir = new PoolDir(named['dir'], named['app'])
          } catch (error) {
            // The last member has just removed it.
            return ((error as Error).cause as { code?: string } | undefined)?.code === 'ENOENT' ? 'gone' : undefined
          }
          // The program relied on it.
          return byDescriptor && !dir.byDescriptor ? undefined : dir
        },
        secret,
        listener,
      )
      if (supervisor === undefined)
        dir?.close()
      return supervisor
    } catch (error) {
      dir?.close()
      // Another directory of this user is at the path.
      if (error instanceof RefusedError && error.setting === 'app')
        return undefined
      throw error
    }
  }

  /**
   * Until the program has let this host in.
   * @param options
   * @param start
   * @param open the directory to join in; `undefined` if it must not be used
   * @param secret
   * @param listener
   */
  private static async enter(
    options: StartOptions,
    start: () => Promise<Launched>,
    open: (launched: Launched) => PoolDir | 'gone' | undefined,
    secret: Uint8Array | undefined,
    listener: Listener,
  ): Promise<Supervisor | undefined> {
    const until = performance.now() + JOIN_WAIT_MS
    // Always named: nobody may get a process with another lock than it wants.
    const settings: JoinSettings = process.platform === 'linux'
      ? { ...options.explicit, osSandbox: options.osSandbox !== false }
      : options.explicit ?? {}
    let lost = 0
    for (let waitMs = 10; ; waitMs = Math.min(waitMs * 2, 250)) {
      const launched = await start()
      const { version, answer } = launched
      const other = version !== VERSION
      if (answer === 'unclear') {
        if (other)
          throw versionMismatch(version)
        return undefined
      }
      const dir = open(launched)
      if (dir === undefined)
        return undefined
      let supervisor: Supervisor | undefined
      try {
        if (dir === 'gone')
          throw new ProcessUnavailableError('the pool directory does not stay')
        const socket = await openControl(dir)
        supervisor = new Supervisor(socket, dir, secret, settings, other ? { onWelcome: () => {}, onEvent: () => {} } : listener)
        await supervisor.welcomed
        if (!other)
          return supervisor
        // It runs already, and ends once the last connection to it is closed.
        await supervisor.leave()
      } catch (error) {
        // It is just ending or beginning, or died and left its process: the
        // next one takes that over. One that says nothing still has the directory.
        const final = error instanceof HandshakeError || error instanceof RefusedError || supervisor?.silent
          || (answer === 'ready' && ++lost === MAX_LOST_STARTS)
          || performance.now() > until
        if (!other && final)
          throw error
      }
      if (other)
        throw versionMismatch(version)
      await new Promise((resolve) => {
        setTimeout(resolve, waitMs)
      })
    }
  }

  /**
   * End the membership. Returns once the program has let go: for the last
   * member that is when the process and its files are gone. No later than
   * after {@link LEAVE_WAIT_MS}.
   */
  async leave(): Promise<void> {
    this.socket.end()
    await within(this.closed, LEAVE_WAIT_MS)
    this.socket.destroy()
  }
}

function welcomeIn(answer: JoinAnswer): Welcome {
  if (answer.type === 'otherVersion')
    throw backendMismatch(answer.version)
  if (answer.type === 'refused')
    throw new RefusedError(answer.setting, answer.running)
  return answer
}

export interface SupervisionListener {
  /**
   * What the supervisors report, in order. A new one repeats what is.
   */
  onEvent: (event: SupervisorEvent) => void
  /**
   * A dead supervisor could not be replaced. It goes on trying, unless it is `final`.
   */
  onFailure: (error: Error, final: boolean) => void
  /**
   * The new supervisor goes by another {@link Supervision.secret}.
   */
  onOtherSecret: () => void
}

/**
 * Keeps this host a member of a supervisor for as long as the sandbox lives.
 * A supervisor that dies leaves the process running; the next one, which any
 * member starts, takes the process over.
 */
export class Supervision {
  private options: StartOptions
  /**
   * Whether to share a backend with the rest of the app, where that is certain.
   */
  private readonly share: boolean
  private readonly listener: SupervisionListener
  private opened: PoolDir | undefined
  /**
   * Others may use the directory too.
   */
  private shared = false
  private supervisor: Supervisor | undefined
  private replacing: Promise<void> | undefined
  private nextWaitMs = 0
  private failing = false
  private stopped = false
  private welcome: Welcome | undefined
  private known: Uint8Array | undefined
  private endWait: (() => void) | undefined
  /**
   * The next supervisor would remove it. The process ends by itself: it
   * watches the main process.
   */
  private readonly removeDir = (): void => this.dir.remove()

  constructor(options: StartOptions, share: boolean, listener: SupervisionListener) {
    this.options = options
    this.share = share
    this.listener = listener
  }

  /**
   * A dead supervisor is being replaced, and no try has failed yet: what
   * became of the process will be known soon.
   */
  get catchingUp(): boolean {
    return this.replacing !== undefined && !this.failing
  }

  /**
   * The descriptor token of all members, known once one supervisor was joined.
   * The same object as long as it has not changed.
   */
  get secret(): Uint8Array {
    return this.known!
  }

  /**
   * The settings that count for all members, once one supervisor was joined.
   */
  get running(): { warmBudgetBytes: number, hostReserveBytes: number } {
    return this.welcome!
  }

  /**
   * The pool directory that the supervisor is in now.
   */
  get dir(): PoolDir {
    return this.opened!
  }

  /**
   * Start one and join it, or the one that the app has.
   */
  async start(): Promise<void> {
    const old = this.opened
    let shared = this.shared
    const listener: Listener = {
      onWelcome: (welcome, dir) => {
        this.opened = dir
        this.shared = shared
        this.welcome = welcome
        // The next supervisor has to go on as this one, whoever starts it.
        const { binaryPath, warmBudgetBytes, hostReserveBytes, mainPid, mainStart } = welcome
        // A link in the caller's own path may lead elsewhere by then.
        const explicit = { ...this.options.explicit }
        if (explicit.binaryPath !== undefined)
          explicit.binaryPath = binaryPath
        this.options = { ...this.options, explicit, binaryPath, warmBudgetBytes, hostReserveBytes }
        if (shared)
          this.options = { ...this.options, main: { pid: mainPid, start: mainStart } }
        const known = this.known
        if (known !== undefined && Buffer.compare(known, welcome.secret) === 0)
          return
        this.known = welcome.secret
        if (known !== undefined)
          this.listener.onOtherSecret()
      },
      onEvent: (event) => {
        if (event.type === 'ready')
          this.nextWaitMs = 0
        this.listener.onEvent(event)
      },
    }
    let supervisor: Supervisor | undefined
    if (old !== undefined && !old.gone) {
      const main = shared ? this.options.main : undefined
      supervisor = await Supervisor.start({ ...this.options, main, dir: old }, this.known, listener)
    } else {
      // Nothing is left to go back to: the last supervisor ended all and removed it.
      if (this.share) {
        shared = true
        supervisor = await Supervisor.share(this.options, this.known, listener)
      }
      if (supervisor === undefined) {
        shared = false
        supervisor = await this.startAlone(listener)
      }
      old?.close()
    }
    this.supervisor = supervisor
    this.failing = false
    supervisor.closed.then(() => {
      this.supervisor = undefined
      if (!this.stopped)
        this.replacing ??= this.replace()
    })
  }

  private async startAlone(listener: Listener): Promise<Supervisor> {
    const dir = await PoolDir.create()
    try {
      return await Supervisor.start({ ...this.options, main: undefined, dir }, this.known, listener)
    } catch (error) {
      dir.remove()
      dir.close()
      throw error
    }
  }

  /**
   * The end of the app's main process ends the backend for good.
   */
  private get mainEnded(): boolean {
    const { mainPid, mainStart } = this.welcome!
    return this.shared && mainPid !== process.pid && isGone(mainPid, mainStart)
  }

  /**
   * This host's exit is the end of all that is in the directory.
   */
  private get endsWithThis(): boolean {
    return !this.shared || (isMainThread && this.welcome!.mainPid === process.pid)
  }

  private async replace(): Promise<void> {
    const { endsWithThis } = this
    if (endsWithThis)
      process.once('exit', this.removeDir)
    // The caller sets `replacing` first, or the end below could not clear it.
    await undefined
    do {
      if (this.nextWaitMs > 0 && !this.stopped) {
        await new Promise<void>((resolve) => {
          const timer = setTimeout(resolve, this.nextWaitMs)
          this.endWait = () => {
            clearTimeout(timer)
            resolve()
          }
        })
      }
      this.nextWaitMs = Math.min(this.nextWaitMs * 2 || RETRY_FIRST_MS, RETRY_MAX_MS)
      if (this.stopped)
        break
      if (this.mainEnded) {
        this.failing = true
        this.listener.onFailure(new ProcessUnavailableError('the main process of this app has ended, and the sandbox process with it'), true)
        break
      }
      try {
        await this.start()
      } catch (error) {
        this.failing = true
        this.listener.onFailure(error as Error, false)
      }
    } while (this.supervisor === undefined)
    if (endsWithThis)
      process.removeListener('exit', this.removeDir)
    this.replacing = undefined
  }

  /**
   * End the membership, and close the directory. For the last member it returns
   * once the process, the supervisor and the directory are gone.
   * @param kill ends the process of a backend that nobody shares, without a supervisor
   */
  async stop(kill: () => void): Promise<void> {
    this.stopped = true
    this.endWait?.()
    await this.replacing
    const left = this.shared ? await this.leaveShared() : await this.end(kill)
    // Nobody else would remove it, and somebody may use it as long as the app runs.
    if (!left && this.endsWithThis)
      process.once('exit', this.removeDir)
    else
      this.dir.close()
  }

  /**
   * Join once more if needed: only a supervisor knows who else is there.
   * `false` if there was none to be had.
   */
  private async leaveShared(): Promise<boolean> {
    for (let tries = 0; tries < 2; tries++) {
      if (this.supervisor === undefined) {
        if (this.dir.gone)
          return true
        if (this.mainEnded) {
          this.dir.remove()
          return true
        }
        await this.start().catch(() => {})
      }
      const { supervisor } = this
      if (supervisor === undefined)
        continue
      await supervisor.leave()
      this.supervisor = undefined
      if (!await this.supervisorDied())
        return true
    }
    return false
  }

  /**
   * It left its process and the directory, and nobody has taken them over, or
   * only a new one that may have no member.
   */
  private async supervisorDied(): Promise<boolean> {
    const until = performance.now() + END_WAIT_MS
    let missing = false
    while (!this.dir.gone) {
      const died = await this.probe()
      // One that answers after its socket was missing is a new one.
      if (died !== undefined)
        return died || (missing && !this.dir.gone)
      missing = true
      // It ends, begins, or died as it ended.
      if (performance.now() > until)
        return true
      await new Promise((resolve) => {
        setTimeout(resolve, 10)
      })
    }
    return false
  }

  /**
   * {@link supervisorDied}, or `undefined` if it has no socket.
   */
  private async probe(): Promise<boolean | undefined> {
    try {
      const socket = await openControl(this.dir)
      // One that is just dying still takes connections. A live one refuses this app.
      const alive = await new Promise<boolean>((resolve) => {
        socket.once('data', () => resolve(true))
        socket.once('end', () => resolve(false))
        socket.once('error', () => resolve(false))
        socket.setTimeout(ALIVE_WAIT_MS, () => resolve(true))
        socket.write(encodeJoin(''))
      })
      socket.destroy()
      return !alive && !this.dir.gone
    } catch (error) {
      const { code } = (error as Error).cause as { code?: string }
      if (code === 'ENOENT')
        return undefined
      // A reset: it died before it took the connection.
      return code === 'ECONNREFUSED' || code === 'ECONNRESET'
    }
  }

  private async end(kill: () => void): Promise<boolean> {
    for (let tries = 0; tries < 2; tries++) {
      if (this.supervisor === undefined && !this.dir.gone)
        await this.start().catch(() => {})
      await this.supervisor?.leave()
      // The supervisor removes it once the process is gone, right before it ends.
      if (this.dir.gone)
        return true
      if (this.supervisor !== undefined)
        break
    }
    kill()
    this.dir.remove()
    return true
  }
}
