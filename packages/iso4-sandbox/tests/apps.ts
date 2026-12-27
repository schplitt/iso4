/**
 * Whole programs that use sandboxes, for tests that need more than one
 * process: each process and thread of them connects to the test, which sends
 * it functions to run. So a test knows what has happened, and when.
 */

import type { ChildProcess } from 'node:child_process'
import type { Cluster } from 'node:cluster'
import type { Server, Socket } from 'node:net'
import { execFileSync, spawn } from 'node:child_process'
import { closeSync, openSync, readFileSync, realpathSync } from 'node:fs'
import { mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { dirname, join } from 'node:path'
import process from 'node:process'
import { createInterface } from 'node:readline'
import { expect, vi } from 'vitest'
import type { PrecompileOptions, Prefix, Sandbox, SandboxOptions, createSandbox } from '../src/index.js'

export interface Traffic { values: unknown[], failures: string[] }

/**
 * What a function gets that runs in a member (member.mjs).
 */
export interface MemberApi {
  label: string
  cluster: Cluster
  process: typeof process
  fs: typeof import('node:fs')
  createSandbox: typeof createSandbox
  sandbox: Sandbox
  prefix: Prefix<any, any>
  kept: Record<string, any> & { traffic: Traffic }
  fork: (label: string, env?: Record<string, string>) => void
  thread: (label: string) => void
  join: (options?: SandboxOptions) => Promise<number>
  leave: () => Promise<void>
  exit: () => void
  prepare: (options: PrecompileOptions<any, any>) => Promise<void>
  call: (name: string, ...args: unknown[]) => Promise<any>
  traffic: () => void
  quiet: () => Promise<Traffic>
}

/**
 * One process or thread of an app.
 */
export class Member {
  readonly label: string
  readonly pid: number
  /**
   * Resolves once the thread or process is gone.
   */
  readonly gone: Promise<void>
  private readonly socket: Socket
  private readonly waiting = new Map<number, PromiseWithResolvers<any>>()
  private lastId = 0

  constructor(socket: Socket, label: string, pid: number) {
    this.socket = socket
    this.label = label
    this.pid = pid
    this.gone = new Promise((resolve) => {
      socket.once('close', () => {
        for (const { reject } of this.waiting.values())
          reject(new Error(`${label} has ended`))
        resolve()
      })
    })
  }

  get running(): boolean {
    return !this.socket.closed
  }

  /**
   * Run a function there. It must not use anything around it, not even an
   * import.
   * @param run
   * @param arg
   */
  do<T, A = undefined>(run: (member: MemberApi, arg: A) => T | Promise<T>, arg?: A): Promise<T> {
    const answer = Promise.withResolvers<T>()
    if (!this.running)
      answer.reject(new Error(`${this.label} has ended`))
    const id = ++this.lastId
    this.waiting.set(id, answer)
    this.socket.write(`${JSON.stringify({ id, code: String(run), arg })}\n`)
    return answer.promise
  }

  answered({ id, value, error }: { id: number, value?: unknown, error?: { name: string, message: string, code?: string } }): void {
    const answer = this.waiting.get(id)!
    this.waiting.delete(id)
    if (error === undefined)
      answer.resolve(value)
    else
      answer.reject(Object.assign(new Error(error.message), error))
  }

  /**
   * End it, and wait for that. For a thread it is its whole process.
   */
  async kill(): Promise<void> {
    if (this.running)
      process.kill(this.pid, 'SIGKILL')
    await this.gone
  }

  /**
   * End it by itself.
   */
  async exit(): Promise<void> {
    this.do((m) => m.exit()).catch(() => {})
    await this.gone
  }
}

export interface Native { pid: number, kind: 'supervisor' | 'sandbox' }

/**
 * One running program with all that it starts.
 */
export class App {
  readonly proc: ChildProcess
  readonly closed: Promise<void>
  /**
   * Every process that was ever part of it.
   */
  readonly pids: Set<number>
  readonly members: Member[] = []
  private readonly expected = new Map<string, PromiseWithResolvers<Member>>()

  constructor(proc: ChildProcess) {
    this.proc = proc
    this.pids = new Set([proc.pid!])
    this.closed = new Promise((resolve) => {
      proc.once('exit', () => resolve())
    })
  }

  private expect(label: string): PromiseWithResolvers<Member> {
    const expected = this.expected.get(label) ?? Promise.withResolvers<Member>()
    this.expected.set(label, expected)
    return expected
  }

  has(member: Member): void {
    this.pids.add(member.pid)
    this.members.push(member)
    this.expect(member.label).resolve(member)
  }

  /**
   * The one with this label, once it runs. Labels are never used twice.
   * @param label
   */
  member(label: string): Promise<Member> {
    return this.expect(label).promise
  }

  /**
   * Start cluster workers or threads from the main process.
   * @param kind
   * @param labels
   */
  async start(kind: 'fork' | 'thread', ...labels: string[]): Promise<Member[]> {
    const main = await this.member('main')
    await main.do((m, [start, all]) => all.forEach((label) => m[start](label)), [kind, labels] as const)
    return Promise.all(labels.map((label) => this.member(label)))
  }

  /**
   * The native programs that run for it.
   */
  natives(): Native[] {
    return execFileSync('ps', ['-axww', '-o', 'pid=,args='], { encoding: 'utf8' }).split('\n').flatMap((line) => {
      const host = / --node-pid (\d+)/.exec(line)?.[1]
      // The supervisor started strace, not the program under it (scripts/check-child-syscalls.sh).
      const traced = /^ *\d+ (?!\S*strace ).*\/iso4-v8\.real /.test(line)
      if (host === undefined || !this.pids.has(Number(host)) || traced)
        return []
      return [{ pid: Number.parseInt(line, 10), kind: line.includes('/iso4-supervisor ') ? 'supervisor' : 'sandbox' }]
    })
  }

  /**
   * It has one supervisor and one sandbox process. The program that a joining
   * member starts may take a moment to end.
   */
  async oneBackend(): Promise<{ supervisor: number, sandbox: number }> {
    return vi.waitFor(() => {
      const natives = this.natives()
      expect(natives.map(({ kind }) => kind).sort()).toEqual(['sandbox', 'supervisor'])
      return Object.fromEntries(natives.map(({ kind, pid }) => [kind, pid])) as { supervisor: number, sandbox: number }
    }, { timeout: 5_000, interval: 10 })
  }
}

/**
 * The directory of a test, with the apps it starts.
 */
export class Stage {
  readonly root: string
  /**
   * The temporary directory of all apps, with nothing in it but backends.
   */
  readonly base: string
  private readonly server: Server
  private readonly apps: App[] = []

  private constructor(root: string, server: Server) {
    this.root = root
    this.base = join(root, 't')
    this.server = server
  }

  static async open(): Promise<Stage> {
    // Not `tmpdir()`: on macOS its path leaves no room for the sockets below.
    const root = realpathSync(await mkdtemp('/tmp/iso4-apps-'))
    const server = createServer()
    const stage = new Stage(root, server)
    server.on('connection', (socket) => stage.connected(socket))
    await mkdir(stage.base)
    await new Promise<void>((resolve) => {
      server.listen(join(root, 'control'), resolve)
    })
    return stage
  }

  private connected(socket: Socket): void {
    let member: Member | undefined
    socket.on('error', () => {})
    const lines = createInterface({ input: socket })
    // It repeats those of the socket.
    lines.on('error', () => {})
    lines.on('line', (line) => {
      const message = JSON.parse(line)
      if (member !== undefined)
        return member.answered(message)
      member = new Member(socket, message.label, message.pid)
      this.apps[message.app]!.has(member)
    })
  }

  /**
   * Write the files of an app. `MEMBER` in them is the module that makes a
   * program a member.
   * @param files
   */
  async write(files: Record<string, string>): Promise<void> {
    for (const [name, text] of Object.entries(files)) {
      const path = join(this.root, name)
      await mkdir(dirname(path), { recursive: true })
      await writeFile(path, text.replaceAll('MEMBER', JSON.stringify(join(import.meta.dirname, 'member.mjs'))))
    }
  }

  /**
   * Start a script as a program of its own.
   * @param script
   * @param env
   */
  app(script: string, env: Record<string, string> = {}): App {
    const stderr = openSync(join(this.root, 'stderr'), 'a')
    const { ISO4_PRIVATE_BACKEND: _, ...inherited } = process.env
    const proc = spawn(process.execPath, [join(this.root, script)], {
      stdio: ['ignore', stderr, stderr],
      env: {
        ...inherited,
        // Without the test runner's own options.
        NODE_OPTIONS: '',
        TMPDIR: this.base,
        APP_CONTROL: join(this.root, 'control'),
        APP_NAME: String(this.apps.length),
        ...env,
      },
    })
    closeSync(stderr)
    const app = new App(proc)
    this.apps.push(app)
    return app
  }

  /**
   * No native program and no directory is left, whether or not the programs
   * that used them still run.
   */
  async nothingLeft(): Promise<void> {
    await vi.waitFor(async () => {
      expect(await readdir(this.base)).toEqual([])
      expect(this.apps.flatMap((app) => app.natives())).toEqual([])
    }, { timeout: 5_000, interval: 10 })
  }

  /**
   * What all programs wrote to stderr.
   */
  get stderr(): string {
    return readFileSync(join(this.root, 'stderr'), 'utf8')
  }

  /**
   * End all apps with SIGKILL. Nothing of them may be left then either.
   */
  async close(): Promise<void> {
    for (const { proc, members } of this.apps) {
      // The main process last: without it a worker would begin a backend of its own.
      for (const { running, pid } of members.toReversed()) {
        if (running)
          process.kill(pid, 'SIGKILL')
      }
      proc.kill('SIGKILL')
    }
    await Promise.all(this.apps.flatMap(({ closed, members }) => [closed, ...members.map(({ gone }) => gone)]))
    try {
      await this.nothingLeft()
    } finally {
      for (const { pid } of this.apps.flatMap((app) => app.natives()))
        process.kill(pid, 'SIGKILL')
      this.server.close()
      await rm(this.root, { recursive: true, force: true })
    }
  }
}
