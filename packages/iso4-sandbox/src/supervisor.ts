/**
 * The program that keeps the sandbox process (DESIGN.md §17): starting it, and
 * what it reports over its control socket (docs/protocol.md §9).
 */

import type { ChildProcess } from 'node:child_process'
import type { Socket } from 'node:net'
import { spawn } from 'node:child_process'
import { existsSync, rmSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { HandshakeError } from './client'
import { FrameReader, VERSION, decodeSupervisorEvent } from './ipc'
import type { SupervisorEvent } from './ipc'

// The only host environment the program and its process get; `*` matches by prefix.
const CHILD_ENV = ['TZ', 'LANG', 'RUST_BACKTRACE', 'LC_*', 'ISO4_*']

/**
 * How long the program may take to open its control socket.
 */
const START_WAIT_MS = 10_000

/**
 * How long {@link Supervisor.leave} waits for the proof that all is gone.
 * Killing a process and reaping it may take the program 5 s.
 */
const LEAVE_WAIT_MS = 10_000

/**
 * A dead supervisor is replaced at once; the tries after one that failed wait
 * this long, doubling up to the maximum.
 */
const RETRY_FIRST_MS = 250
const RETRY_MAX_MS = 30_000

export interface SupervisorOptions {
  /**
   * The program itself.
   */
  path: string
  /**
   * The sandbox program it starts.
   */
  binaryPath: string
  /**
   * The pool directory, owner-only.
   */
  dir: string
  warmBudgetBytes: number
  hostReserveBytes: number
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
 * Start the program and wait until its control socket takes connections.
 * Returns the program's version.
 * @param options
 */
async function launch(options: SupervisorOptions): Promise<string> {
  const proc = spawn(options.path, [
    '--dir',
    options.dir,
    '--binary',
    options.binaryPath,
    '--node-pid',
    String(process.pid),
    '--warm-budget-bytes',
    String(options.warmBudgetBytes),
    '--host-reserve-bytes',
    String(options.hostReserveBytes),
  ], {
    // stderr carries the [iso4-pool] and [iso4-v8] lines.
    stdio: ['ignore', 'pipe', 'inherit'],
    env: Object.fromEntries(Object.entries(process.env).filter(([name]) =>
      CHILD_ENV.some((entry) => entry.endsWith('*') ? name.startsWith(entry.slice(0, -1)) : name === entry))),
  })
  const [version, answer] = (await startLines(proc, options.path)).split('\n')
  // It stays this process's child only if this one is process 1.
  proc.unref()
  if (version !== VERSION && version !== '' && answer !== undefined && answer !== 'ready')
    throw versionMismatch(version!)
  if (answer !== 'ready') {
    throw new ProcessUnavailableError(`the iso4-supervisor program did not start: ${
      answer?.replace(/^error: /, '') || 'it ended without saying why'} (${options.path})`)
  }
  return version!
}

function versionMismatch(version: string): HandshakeError {
  return new HandshakeError(
    `version mismatch: @iso4/sandbox is ${VERSION}, the iso4-supervisor program is ${version}. `
    + 'Install @iso4/sandbox and @iso4/v8-* at the same version.',
    'ERR_VERSION_MISMATCH',
  )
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

function openControl(options: SupervisorOptions): Promise<Socket> {
  return new Promise((resolve, reject) => {
    // Half open: `leave()` ends this side and waits for the other.
    const opening = createConnection({ path: join(options.dir, 'ctl.sock'), allowHalfOpen: true })
    opening.once('error', (error) =>
      reject(new ProcessUnavailableError(`cannot connect to the iso4-supervisor program: ${error.message}`, error)))
    opening.once('connect', () => resolve(opening))
  })
}

/**
 * A connection to a running program. The program ends its process, and
 * itself, once this side is closed.
 */
export class Supervisor {
  /**
   * Resolves once the connection has ended and every event was handed over.
   */
  readonly closed: Promise<void>
  private readonly socket: Socket

  private constructor(socket: Socket, onEvent: (event: SupervisorEvent) => void) {
    this.socket = socket
    const reader = new FrameReader()
    socket.on('data', (chunk) => reader.push(chunk))
    // Its close follows.
    socket.on('error', () => {})
    socket.once('end', () => socket.end())
    socket.once('close', () => reader.close())
    this.closed = (async () => {
      try {
        for (;;) {
          const frame = await reader.readFrame()
          onEvent(decodeSupervisorEvent(frame.messageType, frame.payload))
        }
      } catch {
        // The end, or bytes that are no message: both end the connection.
        socket.destroy()
      }
    })()
  }

  /**
   * Start the program and connect to it.
   * @param options
   * @param onEvent what it reports, in order
   */
  static async start(options: SupervisorOptions, onEvent: (event: SupervisorEvent) => void): Promise<Supervisor> {
    for (let again = false; ; again = true) {
      const version = await launch(options)
      const opening = openControl(options)
      if (version !== VERSION) {
        // It runs already, and ends once a connection to it is closed.
        await opening.then((socket) => new Supervisor(socket, () => {}).leave(), () => {})
        throw versionMismatch(version)
      }
      try {
        return new Supervisor(await opening, onEvent)
      } catch (error) {
        // It died just now and left its process: the next one takes it over.
        if (again)
          throw error
      }
    }
  }

  /**
   * Have the process ended. Returns once it and its files are gone, or after
   * {@link LEAVE_WAIT_MS}.
   */
  async leave(): Promise<void> {
    this.socket.end()
    let timer: ReturnType<typeof setTimeout> | undefined
    await Promise.race([
      this.closed,
      new Promise<void>((resolve) => {
        timer = setTimeout(resolve, LEAVE_WAIT_MS)
      }),
    ])
    clearTimeout(timer)
    this.socket.destroy()
  }
}

/**
 * Access control on the sockets is the directory they live in: a fresh
 * owner-only (0700) one, so the kernel refuses any other local user at connect
 * time. Same model as workerd, postgres and ssh-agent.
 */
export async function makePoolDir(): Promise<string> {
  return mkdtemp(join(tmpdir(), 'iso4-v8-'))
}

/**
 * Keeps one supervisor on the pool directory for as long as the sandbox lives.
 * A supervisor that dies leaves the process running; the next one takes the
 * process over.
 */
export class Supervision {
  private options: SupervisorOptions
  private readonly onEvent: (event: SupervisorEvent) => void
  private readonly onFailure: (error: Error) => void
  private supervisor: Supervisor | undefined
  private replacing: Promise<void> | undefined
  private nextWaitMs = 0
  private failing = false
  private stopped = false
  private endWait: (() => void) | undefined
  /**
   * The next supervisor would remove it. The process ends by itself: it
   * watches this one.
   */
  private readonly removeDir = (): void => {
    try {
      rmSync(this.options.dir, { recursive: true, force: true })
    } catch {
      // Nothing more can be done during an exit.
    }
  }

  /**
   * @param options
   * @param onEvent what the supervisors report, in order. A new one repeats what is
   * @param onFailure a dead supervisor could not be replaced; it goes on trying
   */
  constructor(options: SupervisorOptions, onEvent: (event: SupervisorEvent) => void, onFailure: (error: Error) => void) {
    this.options = options
    this.onEvent = onEvent
    this.onFailure = onFailure
  }

  /**
   * A dead supervisor is being replaced, and no try has failed yet: what
   * became of the process will be known soon.
   */
  get catchingUp(): boolean {
    return this.replacing !== undefined && !this.failing
  }

  /**
   * Start one and connect to it.
   */
  async start(): Promise<void> {
    const supervisor = await Supervisor.start(this.options, (event) => {
      if (event.type === 'ready')
        this.nextWaitMs = 0
      this.onEvent(event)
    })
    this.supervisor = supervisor
    this.failing = false
    supervisor.closed.then(() => {
      this.supervisor = undefined
      if (!this.stopped)
        this.replacing ??= this.replace()
    })
  }

  private async replace(): Promise<void> {
    process.once('exit', this.removeDir)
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
      try {
        // A supervisor that nobody joined in time ended all and removed it.
        if (!this.stopped && !existsSync(this.options.dir))
          this.options = { ...this.options, dir: await makePoolDir() }
        await this.start()
      } catch (error) {
        this.failing = true
        this.onFailure(error as Error)
      }
    } while (this.supervisor === undefined && !this.stopped)
    process.removeListener('exit', this.removeDir)
    this.replacing = undefined
  }

  /**
   * End the process, the supervisor and their directory.
   * @param kill ends the process without a supervisor
   */
  async stop(kill: () => void): Promise<void> {
    this.stopped = true
    this.endWait?.()
    await this.replacing
    for (let tries = 0; tries < 2; tries++) {
      if (this.supervisor === undefined)
        await this.start().catch(() => {})
      await this.supervisor?.leave()
      // The supervisor removes it once the process is gone, right before it ends.
      if (!existsSync(this.options.dir))
        return
      if (this.supervisor !== undefined)
        break
    }
    kill()
    await rm(this.options.dir, { recursive: true, force: true }).catch(() => {})
  }
}
