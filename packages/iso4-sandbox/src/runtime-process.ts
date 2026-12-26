/**
 * Everything that belongs to one sandbox process: how to reach it, its
 * connections, and how it ended.
 */

import type { ChildProcess } from 'node:child_process'
import type { RuntimeIpcClient } from './client'
import { ConnectionRegistry } from './pool'
import type { ConnectFn } from './pool'

/**
 * How long the runs of a lost connection wait for the process's exit: a
 * dying process closes its sockets before its exit is reported.
 */
const EXIT_WAIT_MS = 500

export class RuntimeProcess {
  readonly proc: ChildProcess
  readonly socketPath: string
  /**
   * What runs share. `stats()` has a connection of its own.
   */
  readonly connections: ConnectionRegistry
  /**
   * One wait per lost connection, shared by its runs.
   */
  private readonly waits = new WeakMap<object, Promise<void>>()
  private readonly pending = new Set<() => void>()
  private over = false

  constructor(proc: ChildProcess, socketPath: string, connect: ConnectFn) {
    this.proc = proc
    this.socketPath = socketPath
    this.connections = new ConnectionRegistry(connect)
    proc.once('exit', () => this.endWaits())
  }

  /**
   * `true` is proof, `false` only means no exit was seen.
   */
  get exited(): boolean {
    return this.proc.exitCode !== null || this.proc.signalCode !== null
  }

  /**
   * How it ended, for messages.
   */
  get exitText(): string {
    return `exit code ${this.proc.exitCode}, signal ${this.proc.signalCode}`
  }

  /**
   * {@link exited}, after giving the exit {@link EXIT_WAIT_MS} to be reported.
   * @param connection identifies the lost connection
   */
  async exitedAfterLoss(connection: object): Promise<boolean> {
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
        timer = setTimeout(settle, EXIT_WAIT_MS)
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
   * End the process and its connections.
   * @param statsClient the connection outside the registry
   */
  async dispose(statsClient: RuntimeIpcClient): Promise<void> {
    await this.connections.dispose()
    await statsClient.dispose()
    this.proc.kill()
  }
}
