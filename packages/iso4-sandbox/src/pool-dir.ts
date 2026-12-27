/**
 * The pool directory as this host reaches it. Another local user may be able to
 * put another directory at its path, so on Linux the path is used only once.
 */

import type { BigIntStats } from 'node:fs'
import { closeSync, constants, existsSync, fstatSync, lstatSync, openSync, readdirSync, readlinkSync, rmSync, rmdirSync, statSync } from 'node:fs'
import { mkdtemp } from 'node:fs/promises'
import { randomBytes } from 'node:crypto'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import process from 'node:process'
import { ConnectionLostError } from './client'
import { ProcessUnavailableError } from './supervisor'

function isSame(one: BigIntStats, other: BigIntStats): boolean {
  return one.dev === other.dev && one.ino === other.ino
}

export class PoolDir {
  /**
   * For people and the start of a program; it may lead elsewhere by now.
   */
  readonly path: string
  /**
   * The name of the app that the directory belongs to. A supervisor of another
   * one refuses this host.
   */
  readonly app: string
  /**
   * Whether everything in it is reached through the open directory. Otherwise
   * it is reached by its path.
   */
  readonly byDescriptor: boolean
  /**
   * `undefined` once closed: the number may then be another file's.
   */
  private fd: number | undefined
  private readonly stats: BigIntStats

  /**
   * Opens a directory that exists. Throws unless it belongs to this user and
   * nobody else has a right on it.
   * @param path
   * @param app
   */
  constructor(path: string, app: string) {
    this.path = path
    this.app = app
    const unusable = (reason: string, cause?: unknown): ProcessUnavailableError =>
      new ProcessUnavailableError(`cannot use the pool directory ${path}: ${reason}`, cause)
    let fd: number
    try {
      // Node marks it as not to be inherited.
      fd = openSync(path, constants.O_RDONLY | constants.O_DIRECTORY | constants.O_NOFOLLOW)
    } catch (error) {
      throw unusable((error as Error).message, error)
    }
    this.fd = fd
    this.stats = fstatSync(fd, { bigint: true })
    if (this.stats.uid !== BigInt(process.geteuid!()) || (this.stats.mode & 0o077n) !== 0n) {
      this.close()
      throw unusable('it belongs to another user, or others have rights on it')
    }
    this.byDescriptor = process.platform === 'linux' && isUsable(fd, this.stats)
  }

  /**
   * A new one for this host alone.
   */
  static async create(): Promise<PoolDir> {
    // Owner-only (0700), so the kernel refuses any other local user.
    const path = await mkdtemp(resolve(tmpdir(), 'iso4-v8-'))
    return new PoolDir(path, randomBytes(16).toString('base64url'))
  }

  /**
   * How to reach something in it right now. Never keep the result: it is
   * another directory's once this one is closed.
   * @param name
   */
  at(name: string): string {
    if (this.fd === undefined)
      throw new ConnectionLostError(new Error('the pool directory is closed'))
    return join(this.byDescriptor ? `/proc/self/fd/${this.fd}` : this.path, name)
  }

  /**
   * It was removed.
   */
  get gone(): boolean {
    if (this.fd === undefined)
      return true
    return this.byDescriptor ? readlinkSync(this.at('.')).endsWith(' (deleted)') : !existsSync(this.path)
  }

  /**
   * Remove it with all that is in it, but never another one at its path.
   */
  remove(): void {
    try {
      if (this.gone || !isSame(statSync(this.at('.'), { bigint: true }), this.stats))
        return
      for (const name of readdirSync(this.at('.')))
        rmSync(this.at(name), { recursive: true, force: true })
      // Where it is now.
      const path = this.byDescriptor ? readlinkSync(this.at('.')) : this.path
      if (isSame(lstatSync(path, { bigint: true }), this.stats))
        rmdirSync(path)
    } catch {
      // Nothing more can be done.
    }
  }

  close(): void {
    const { fd } = this
    this.fd = undefined
    if (fd !== undefined)
      closeSync(fd)
  }
}

/**
 * Whether this host can reach what is in this directory through an open one.
 * @param path
 */
export function goesByDescriptor(path: string): boolean {
  if (process.platform !== 'linux')
    return false
  try {
    const fd = openSync(path, constants.O_RDONLY | constants.O_DIRECTORY)
    try {
      return isUsable(fd, fstatSync(fd, { bigint: true }))
    } finally {
      closeSync(fd)
    }
  } catch {
    return false
  }
}

function isUsable(fd: number, stats: BigIntStats): boolean {
  try {
    return isSame(statSync(`/proc/self/fd/${fd}`, { bigint: true }), stats)
  } catch {
    // Without /proc.
    return false
  }
}
