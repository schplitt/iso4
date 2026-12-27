/**
 * Everything that belongs to one sandbox process: how to reach it, its
 * connections, and how it ended.
 */

import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { constants } from 'node:os'
import { dirname, join } from 'node:path'
import process from 'node:process'
import type { RuntimeIpcClient } from './client'
import type { RuntimeStatsPayload, SupervisorEvent } from './ipc'
import { ConnectionRegistry, closeWhenQuiescent } from './pool'
import type { PoolDir } from './pool-dir'
import type { Supervision } from './supervisor'

/**
 * How long the runs of a lost connection wait for the process's exit: a
 * dying process closes its sockets before its exit is reported.
 */
const EXIT_WAIT_MS = 500

/**
 * The same while the supervisor is being replaced: the next one says it.
 */
const CATCH_UP_WAIT_MS = 5_000

export class RuntimeProcess {
  readonly id: bigint
  readonly pid: number
  /**
   * Its pool directory, and its socket in there.
   */
  readonly dir: PoolDir
  readonly socket: string
  /**
   * What runs share. `stats()` has a connection of its own.
   */
  readonly connections: ConnectionRegistry
  /**
   * The descriptor token of every connection to it. A process does not outlive
   * its token: warm copies in it know no other.
   */
  readonly token: Uint8Array
  /**
   * One wait per lost connection, shared by its runs.
   */
  private readonly waits = new WeakMap<object, Promise<void>>()
  private readonly pending = new Set<() => void>()
  private over = false
  private end: string | undefined
  private readonly seenGone = Promise.withResolvers<void>()
  private readonly connect: () => Promise<RuntimeIpcClient>
  /**
   * The connection for `stats()`: outside the registry, so that a snapshot
   * answers even while every run slot is busy.
   */
  private statsClient: Promise<RuntimeIpcClient> | undefined
  /**
   * Every connection to it, `stats()` included, until its end was noticed.
   */
  private readonly open = new Set<RuntimeIpcClient>()
  private remembers: object = {}
  private readonly supervision: Supervision

  constructor(
    ready: Extract<SupervisorEvent, { type: 'ready' }>,
    connect: (process: RuntimeProcess) => Promise<RuntimeIpcClient>,
    supervision: Supervision,
  ) {
    this.id = ready.id
    this.supervision = supervision
    this.pid = ready.pid
    this.dir = supervision.dir
    this.token = supervision.secret
    this.socket = ready.socket
    this.connect = async () => {
      const client = await connect(this)
      // First: a connection that ended by now may have ended before this one began.
      this.noticeEnds()
      this.open.add(client)
      return client
    }
    this.connections = new ConnectionRegistry(this.connect)
  }

  /**
   * For one connection that is opened at once, see {@link PoolDir.at}.
   */
  get socketPath(): string {
    return this.dir.at(this.socket)
  }

  /**
   * The supervisor saw that it is gone.
   * @param how for messages
   */
  ended(how: string): void {
    this.end = how
    this.endWaits()
    this.connections.retire()
    this.seenGone.resolve()
  }

  /**
   * Resolves once it was seen to be gone.
   */
  get gone(): Promise<void> {
    return this.seenGone.promise
  }

  /**
   * Stands for the prefixes the process holds for this sandbox. It drops them
   * when the last connection ends; once that may have happened, this is
   * another object.
   */
  get memory(): object {
    this.noticeEnds()
    return this.remembers
  }

  private noticeEnds(): void {
    for (const client of this.open) {
      if (client.usable)
        continue
      this.open.delete(client)
      // One this side did not close can have ended earlier than seen here,
      // before the others began.
      if (!client.closedInOrder || this.open.size === 0)
        this.remembers = {}
    }
  }

  async openStats(): Promise<RuntimeIpcClient> {
    const open = this.statsClient
    const client = await open?.catch(() => undefined)
    if (client?.usable)
      return client
    // Another caller may have opened the next one meanwhile.
    if (this.statsClient === open || this.statsClient === undefined)
      this.statsClient = this.connect()
    return this.statsClient
  }

  async stats(): Promise<RuntimeStatsPayload> {
    return (await this.openStats()).stats()
  }

  /**
   * It ends on purpose, once its connections are closed.
   */
  async leave(): Promise<void> {
    await Promise.all([this.connections.leave(), this.leaveStats()])
  }

  /**
   * Close the connection for `stats()`; the next `stats()` opens another.
   */
  async leaveStats(): Promise<void> {
    const open = this.statsClient
    this.statsClient = undefined
    await open?.then(closeWhenQuiescent, () => {})
  }

  async closeStats(): Promise<void> {
    await this.statsClient?.then((client) => client.dispose(), () => {})
  }

  /**
   * `true` is proof, `false` only means no exit was seen.
   */
  get exited(): boolean {
    return this.end !== undefined
  }

  /**
   * How it ended, for messages.
   */
  get exitText(): string {
    return this.end ?? 'still running'
  }

  /**
   * {@link exited}, after giving the exit {@link EXIT_WAIT_MS} to be reported,
   * or {@link CATCH_UP_WAIT_MS}.
   * @param connection identifies the lost connection
   * @param soon it hung up on a new connection, which a process does that is about to exit
   */
  async exitedAfterLoss(connection: object, soon = false): Promise<boolean> {
    if (this.exited || this.over)
      return this.exited
    let wait = this.waits.get(connection)
    if (wait === undefined) {
      wait = new Promise((resolve) => {
        let timer: ReturnType<typeof setTimeout> | undefined
        const settle = (): void => {
          clearTimeout(timer)
          this.pending.delete(settle)
          resolve()
        }
        timer = setTimeout(settle, soon || this.supervision.catchingUp ? CATCH_UP_WAIT_MS : EXIT_WAIT_MS)
        this.pending.add(settle)
      })
      this.waits.set(connection, wait)
    }
    await wait
    return this.exited
  }

  /**
   * End every wait for the exit now, and start no other.
   */
  endWaits(): void {
    this.over = true
    for (const settle of this.pending)
      settle()
  }

  /**
   * End it without a supervisor. Its number alone could be another process's
   * by now, so the start time has to match the one the supervisor noted.
   * `false` if it is gone, or cannot be told apart from another.
   */
  kill(): boolean {
    try {
      // `crates/pool/src/layout.rs`: the pid, then the start time.
      const noted = readFileSync(this.dir.at(join(dirname(this.socket), 'process')))
      return noted.readUInt32BE(0) === this.pid && startsAt(this.pid, noted.readBigUInt64BE(4))
        && process.kill(this.pid, 'SIGKILL')
    } catch {
      return false
    }
  }
}

/**
 * Whether the process that started then has ended. `false` if it cannot be told.
 * @param pid
 * @param start
 */
export function isGone(pid: number, start: bigint): boolean {
  try {
    return !startsAt(pid, start)
  } catch (error) {
    // No such process: the first two from /proc, the last from `ps`.
    const { code, status } = error as { code?: string, status?: number }
    return code === 'ENOENT' || code === 'ESRCH' || status === 1
  }
}

/**
 * Whether the process with this number is the one that started then, and runs.
 * @param pid
 * @param start as `crates/pool/src/peer.rs` reads it
 */
function startsAt(pid: number, start: bigint): boolean {
  if (process.platform === 'linux') {
    // The name before it may hold spaces and parentheses.
    const stat = readFileSync(`/proc/${pid}/stat`, 'latin1')
    const fields = stat.slice(stat.lastIndexOf(')') + 2).split(' ')
    return fields[19] === String(start) && !['Z', 'X'].includes(fields[0]!)
  }
  // macOS: microseconds since 1970, and `ps` knows the second. A number comes
  // back only after all others were used, which takes far longer.
  const text = execFileSync('/bin/ps', ['-o', 'lstart=', '-p', String(pid)], {
    encoding: 'utf8',
    env: { LC_ALL: 'C', TZ: 'UTC' },
    stdio: ['ignore', 'pipe', 'ignore'],
  })
  return Date.parse(`${text.trim()} UTC`) / 1000 === Number(start / 1_000_000n)
}

/**
 * How a process ended, for messages.
 * @param gone
 */
export function endText(gone: Extract<SupervisorEvent, { type: 'gone' }>): string {
  if (gone.containerFull)
    return `ended for want of memory: ${gone.text}`
  if (gone.exit === undefined)
    return gone.text
  const { code, signal } = gone.exit
  const name = Object.entries(constants.signals).find(([, value]) => value === signal)?.[0]
  return `exit code ${code}, signal ${name ?? signal}`
}
