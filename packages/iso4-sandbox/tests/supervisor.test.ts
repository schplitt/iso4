/**
 * The program that keeps the sandbox process: what a broken install looks
 * like, what it inherits, and that nothing is left behind however the host ends.
 */

import type { SpawnOptions } from 'node:child_process'
import { execFileSync, spawn } from 'node:child_process'
import { existsSync, readdirSync, readlinkSync } from 'node:fs'
import { chmod, mkdtemp, readFile, readlink, rm, symlink, writeFile } from 'node:fs/promises'
import { createConnection, createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { afterAll, afterEach, beforeAll, describe, expect, test, vi } from 'vitest'
import * as binary from '../src/binary.js'
import { createSandbox } from '../src/index.js'
import type { Sandbox } from '../src/index.js'
import { VERSION } from '../src/ipc.js'
import { PoolDir } from '../src/pool-dir.js'
import { Supervisor } from '../src/supervisor.js'
import { paused, processOf, socketPathOf, supervisorOf, supervisorPid } from './internals.js'

vi.mock('../src/binary.js', { spy: true })
vi.mock('node:child_process', { spy: true })

const LINUX = process.platform === 'linux'
// strace stands between the supervisor and its process (scripts/check-child-syscalls.sh).
const TRACED = process.env['ISO4_TRACED'] !== undefined

let dir: string

beforeAll(async () => {
  dir = await mkdtemp(join(tmpdir(), 'iso4-supervisor-test-'))
})

afterAll(async () => {
  await rm(dir, { recursive: true, force: true })
})

afterEach(() => {
  vi.mocked(binary.resolveSupervisorBinary).mockReset()
})

async function program(name: string, body: string): Promise<string> {
  const path = join(dir, name)
  await writeFile(path, `#!/bin/sh\n${body}\n`)
  await chmod(path, 0o755)
  return path
}

function runs(pid: number): boolean {
  try {
    return process.kill(pid, 0)
  } catch {
    return false
  }
}

/**
 * A dead process that is not the supervisor's own child keeps its pid until
 * the system has collected it.
 * @param pid
 */
async function isGone(pid: number): Promise<void> {
  await vi.waitFor(() => expect(runs(pid)).toBe(false), { timeout: 2_000, interval: 5 })
}

describe('an install that does not work', () => {
  const withSupervisor = (path: string): Promise<unknown> => {
    vi.mocked(binary.resolveSupervisorBinary).mockReturnValue(path)
    return createSandbox()
  }

  test('a missing program', async () => {
    await expect(withSupervisor(join(dir, 'missing'))).rejects.toMatchObject({
      code: 'ERR_CHILD_UNREACHABLE',
      message: expect.stringContaining('ENOENT'),
    })
  })

  test('a program that may not be run', async () => {
    const path = join(dir, 'plain-file')
    await writeFile(path, 'no program')
    await expect(withSupervisor(path)).rejects.toMatchObject({
      code: 'ERR_CHILD_UNREACHABLE',
      message: expect.stringContaining('EACCES'),
    })
  })

  test('a program of another version, also if it knows other arguments', async () => {
    const path = await program('other-version', 'echo 0.0.0; echo "error: unknown argument: --dir"; exit 1')
    await expect(withSupervisor(path)).rejects.toMatchObject({
      code: 'ERR_VERSION_MISMATCH',
      message: expect.stringMatching(/iso4-supervisor program is 0\.0\.0/),
    })
  })

  test('a program of another version that starts is ended', async () => {
    const link = join(dir, 'other-version-link')
    await symlink(binary.resolveSupervisorBinary(), link)
    const path = await program('other-version-starts', [
      `mkfifo '${link}.out'`,
      `sed '1s/.*/0.0.0/' < '${link}.out' &`,
      `exec '${link}' "$@" > '${link}.out'`,
    ].join('\n'))
    await expect(withSupervisor(path)).rejects.toMatchObject({
      code: 'ERR_VERSION_MISMATCH',
      message: expect.stringMatching(/iso4-supervisor program is 0\.0\.0/),
    })
    await vi.waitFor(() => {
      expect(execFileSync('ps', ['-axww', '-o', 'args='], { encoding: 'utf8' })).not.toContain(`${link} --dir`)
    }, { timeout: 2_000, interval: 20 })
  })

  test('a program of another version that dies right after its start', async () => {
    await expect(withSupervisor(await program('other-version-dies', 'echo 0.0.0; echo ready'))).rejects.toMatchObject({
      code: 'ERR_VERSION_MISMATCH',
    })
  })

  test('a program that dies before anybody joined: the next one ends its process and starts another', async () => {
    const link = join(dir, 'dies-link')
    await symlink(binary.resolveSupervisorBinary(), link)
    // The first start is killed once its process listens, before the host hears `ready`.
    const path = await program('dies-at-once', [
      `if [ -e '${link}.out' ]; then exec '${link}' "$@"; fi`,
      `mkfifo '${link}.out'`,
      `while read -r line; do`,
      `  if [ "$line" = ready ]; then`,
      `    until [ -e "$2/1.1/sock" ] && [ -s "$2/1.1/process" ]; do [ -d "$2" ] || exit; sleep 0.02; done`,
      `    cp "$2/1.1/process" '${link}.process'`,
      `    pkill -9 -f '${link} --dir'`,
      `  fi`,
      `  echo "$line"`,
      `done < '${link}.out' &`,
      `exec '${link}' "$@" > '${link}.out'`,
    ].join('\n'))
    const sandbox = await withSupervisor(path) as Sandbox
    const { pid } = processOf(sandbox)
    if (!TRACED) {
      const before = (await readFile(`${link}.process`)).readUInt32BE(0)
      expect(before).not.toBe(pid)
      await isGone(before)
    }
    expect((await sandbox.run({ code: 'export default 1' })).ok).toBe(true)
    const pool = join(socketPathOf(sandbox), '../..')
    await sandbox.dispose()
    expect(existsSync(pool)).toBe(false)
    await isGone(pid)
  })

  test('a program that ends without a word', async () => {
    await expect(withSupervisor(await program('silent', 'exit 1'))).rejects.toMatchObject({
      code: 'ERR_CHILD_UNREACHABLE',
      message: expect.stringContaining('ended without saying why'),
    })
  })

  test('a program that takes the connection and never answers', async () => {
    const pool = await mkdtemp(join(dir, 'silent-'))
    const asked: Promise<unknown>[] = []
    const connected = Promise.withResolvers<void>()
    const closed = Promise.withResolvers<void>()
    const server = createServer((socket) => {
      asked.push(new Promise((resolve) => {
        socket.once('data', resolve)
      }))
      socket.once('close', () => closed.resolve())
      connected.resolve()
    })
    await new Promise<void>((resolve) => {
      server.listen(join(pool, 'ctl.sock'), resolve)
    })
    const path = await program('never-answers', `echo ${VERSION}; echo running; echo "dir $2"`)
    const poolDir = new PoolDir(pool, 'a')
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      let error: unknown
      const failed = Supervisor.start(
        { path, binaryPath: '/x', dir: poolDir, warmBudgetBytes: 1, hostReserveBytes: 0 },
        undefined,
        { onWelcome: () => {}, onEvent: () => {} },
      ).catch((reason) => {
        error = reason
      })
      await connected.promise
      await asked[0]
      await vi.advanceTimersByTimeAsync(9_999)
      expect(error).toBeUndefined()
      await vi.advanceTimersByTimeAsync(1)
      await failed
      expect(error).toMatchObject({
        code: 'ERR_CHILD_UNREACHABLE',
        message: expect.stringContaining('did not answer within 10000 ms'),
      })
      await closed.promise
      expect(asked).toHaveLength(1)
    } finally {
      vi.useRealTimers()
      server.close()
      poolDir.close()
    }
  })

  test.each([
    // id, wasReady, otherVersion, noMemory, containerFull, exitKind, exitValue, retryMs
    ['Gone', 2, [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]],
    ['Unavailable', 3, [1]],
  ])('no memory left for the sandbox process: %s with `noMemory`', async (name, type, fields) => {
    const path = join(dir, `no-memory-${name}.mjs`)
    await writeFile(path, `#!${process.execPath}
      import { createServer } from 'node:net'
      const text = Buffer.from('cannot start: no memory')
      const fields = Buffer.from(${JSON.stringify(fields)})
      const frame = (type, payload) => {
        const head = Buffer.alloc(5)
        head.writeUInt32BE(payload.length + 1)
        head[4] = type
        return Buffer.concat([head, payload])
      }
      const block = (bytes) => {
        const length = Buffer.alloc(4)
        length.writeUInt32BE(bytes.length)
        return Buffer.concat([length, bytes])
      }
      // The version, both numbers, the program, the main process, the secret.
      const welcome = Buffer.concat([
        block(Buffer.from('${VERSION}')), Buffer.alloc(16), block(Buffer.from('/x')), Buffer.alloc(12), block(Buffer.alloc(16)),
      ])
      createServer((socket) => {
        socket.write(Buffer.concat([frame(4, welcome), frame(${type}, Buffer.concat([fields, Buffer.from([0, 0, 0, text.length]), text]))]))
        socket.resume().once('end', () => process.exit(0))
      }).listen(process.argv[process.argv.indexOf('--dir') + 1] + '/ctl.sock', () => {
        process.stdout.end('${VERSION}\\nready\\ndir /x\\n')
      })
    `)
    await chmod(path, 0o755)
    await expect(withSupervisor(path)).rejects.toMatchObject({
      code: 'ERR_CAPACITY_MEMORY',
      message: expect.stringContaining('cannot start: no memory'),
    })
  })

  test('a sandbox program of another version', async () => {
    // Its greeting is laid out differently past the version.
    const path = join(dir, 'other-v8.mjs')
    await writeFile(path, `#!${process.execPath}
      import { createServer } from 'node:net'
      const socketPath = process.argv[process.argv.indexOf('--socket') + 1]
      createServer((socket) => {
        socket.on('error', () => {})
        const hello = Buffer.concat([Buffer.from([5, 1, 0, 0, 0, 5]), Buffer.from('0.0.0')])
        const length = Buffer.alloc(4)
        length.writeUInt32BE(hello.length)
        socket.once('data', () => socket.write(Buffer.concat([length, hello])))
      }).listen(socketPath)
    `)
    await chmod(path, 0o755)
    await expect(createSandbox({ binaryPath: path })).rejects.toMatchObject({
      code: 'ERR_VERSION_MISMATCH',
      message: expect.stringContaining('0.0.0'),
    })
  })
})

describe('what the programs inherit', () => {
  test.runIf(LINUX && !TRACED)('no open file of the host, a listening socket for one', async () => {
    const server = createServer()
    const path = join(dir, 'listening.sock')
    await new Promise<void>((resolve) => {
      server.listen(path, resolve)
    })
    // Node marks its own files as not to be inherited; a native library may not.
    const { fd } = (server as unknown as { _handle: { fd: number } })._handle
    const { spawn: realSpawn } = await vi.importActual<typeof import('node:child_process')>('node:child_process')
    vi.mocked(spawn).mockImplementationOnce(((path: string, args: string[], options: SpawnOptions) =>
      realSpawn(path, args, { ...options, stdio: [...options.stdio as [], fd, fd] })) as typeof spawn)
    const inode = readlinkSync(`/proc/self/fd/${fd}`)
    const sandbox = await createSandbox()
    try {
      expect(spawn).toHaveBeenCalled()
      for (const pid of [supervisorPid(sandbox), processOf(sandbox).pid]) {
        const open = readdirSync(`/proc/${pid}/fd`).map((name) => {
          try {
            return { name, target: readlinkSync(`/proc/${pid}/fd/${name}`) }
          } catch {
            return { name, target: '' }
          }
        })
        expect(open.length).toBeGreaterThan(3)
        const stderr = readlinkSync('/proc/self/fd/2')
        for (const { name, target } of open) {
          expect(target).not.toBe(inode)
          if (name === '1')
            expect(target).toBe('/dev/null')
          if (name === '2')
            expect(target).toBe(stderr)
        }
      }
      // With the host's own one closed, nobody listens any more.
      await new Promise((resolve) => {
        server.close(resolve)
      })
      await expect(new Promise((resolve, reject) => {
        createConnection(path).once('connect', resolve).once('error', reject)
      })).rejects.toThrow()
    } finally {
      await sandbox.dispose()
    }
  })
})

describe('a supervisor that dies', () => {
  /**
   * A program that can be taken away: only a link to the real one.
   */
  async function removable(): Promise<string> {
    const path = join(dir, `link-${crypto.randomUUID()}`)
    await symlink(binary.resolveSupervisorBinary(), path)
    vi.mocked(binary.resolveSupervisorBinary).mockReturnValue(path)
    return path
  }

  async function newSupervisor(socketPath: string, old: number): Promise<number> {
    return vi.waitFor(() => {
      const pid = supervisorOf(socketPath)
      expect(pid).not.toBe(old)
      return pid
    }, { timeout: 5_000, interval: 10 })
  }

  test('running and new calls go on, and the next one takes the process over', async () => {
    const sandbox = await createSandbox()
    const { pid } = processOf(sandbox)
    const prefix = await sandbox.prepare({ id: 'p', code: 'let n = 0; export const count = () => ++n' })
    expect(await prefix.call({ export: 'count' })).toMatchObject({ value: 1 })
    let open!: () => void
    const held = new Promise<void>((resolve) => {
      open = resolve
    })
    const running = sandbox.run({ code: 'await hold(); export default 1', globals: { hold: () => held } })
    let supervisor = supervisorPid(sandbox)
    for (let round = 0; round < 3; round++) {
      process.kill(supervisor, 'SIGKILL')
      expect((await sandbox.run({ code: 'export default 1' })).ok).toBe(true)
      supervisor = await newSupervisor(socketPathOf(sandbox), supervisor)
    }
    open()
    expect((await running).ok).toBe(true)
    expect(await prefix.call({ export: 'count' })).toMatchObject({ value: 2 })
    expect(sandbox.alive).toBe(true)
    if (!TRACED)
      expect(processOf(sandbox).pid).toBe(pid)
    // It got the process for real: it ends it.
    const pool = join(socketPathOf(sandbox), '../..')
    await sandbox.dispose()
    expect(existsSync(pool)).toBe(false)
    await isGone(pid)
  })

  test('dispose() right after it ends the process', async () => {
    const sandbox = await createSandbox()
    const { pid } = processOf(sandbox)
    const pool = join(socketPathOf(sandbox), '../..')
    process.kill(supervisorPid(sandbox), 'SIGKILL')
    await sandbox.dispose()
    expect(existsSync(pool)).toBe(false)
    await isGone(pid)
  })

  test('without a new one calls go on, and dispose() ends the process itself', async () => {
    const link = await removable()
    const sandbox = await createSandbox()
    const { pid } = processOf(sandbox)
    const pool = join(socketPathOf(sandbox), '../..')
    const supervisor = supervisorPid(sandbox)
    await rm(link)
    process.kill(supervisor, 'SIGKILL')
    // Time for a try or two.
    await new Promise((resolve) => {
      setTimeout(resolve, 400)
    })
    expect((await sandbox.run({ code: 'export default 1' })).ok).toBe(true)
    expect(process.listenerCount('exit')).toBeGreaterThan(0)
    await sandbox.dispose()
    expect(existsSync(pool)).toBe(false)
    await isGone(pid)
  })

  test('dispose() then ends a process that answers nothing too, but none that only has its number', async () => {
    const link = await removable()
    const sandboxes = [await createSandbox(), await createSandbox()]
    const [stopped, other] = sandboxes.map(processOf)
    const noted = join(socketPathOf(sandboxes[1]!), '../process')
    const supervisors = sandboxes.map(supervisorPid)
    await rm(link)
    for (const supervisor of supervisors)
      process.kill(supervisor, 'SIGKILL')
    await paused(stopped!)
    // As if the number had gone to a process that started at another time.
    const bytes = await readFile(noted)
    bytes.writeBigUInt64BE(bytes.readBigUInt64BE(4) + 7_000_000n, 4)
    await chmod(noted, 0o600)
    await writeFile(noted, bytes)
    await Promise.all(sandboxes.map((sandbox) => sandbox.dispose()))
    await isGone(stopped!.pid)
    expect(runs(other!.pid)).toBe(true)
    other!.kill('SIGKILL')
    await isGone(other!.pid)
  })

  test('the next one gets a new directory and process when the old ones are gone', async () => {
    const link = await removable()
    const real = await readlink(link)
    const sandbox = await createSandbox()
    const { pid } = processOf(sandbox)
    const prefix = await sandbox.prepare({ id: 'p', code: 'export default () => 1' })
    const pool = join(socketPathOf(sandbox), '../..')
    const supervisor = supervisorPid(sandbox)
    const { supervision } = (sandbox as unknown as { processes: { supervision: { secret: Uint8Array } } }).processes
    const { secret } = supervision
    expect(secret).toHaveLength(16)
    await rm(link)
    process.kill(supervisor, 'SIGKILL')
    process.kill(pid, 'SIGKILL')
    await rm(pool, { recursive: true })
    await symlink(real, link)
    await vi.waitFor(async () => {
      expect(await prefix.call({ export: 'default' })).toMatchObject({ value: 1 })
    }, { timeout: 5_000, interval: 50 })
    expect(processOf(sandbox).pid).not.toBe(pid)
    const next = join(socketPathOf(sandbox), '../..')
    expect(next).not.toBe(pool)
    expect(supervision.secret).toEqual(secret)
    await sandbox.dispose()
    expect(existsSync(next)).toBe(false)
  })

  test('one that can be started again later takes the process over then', async () => {
    const link = await removable()
    const real = await readlink(link)
    const sandbox = await createSandbox()
    const { pid } = processOf(sandbox)
    const supervisor = supervisorPid(sandbox)
    await rm(link)
    process.kill(supervisor, 'SIGKILL')
    await new Promise((resolve) => {
      setTimeout(resolve, 100)
    })
    await symlink(real, link)
    await newSupervisor(socketPathOf(sandbox), supervisor)
    if (!TRACED)
      expect(processOf(sandbox).pid).toBe(pid)
    expect((await sandbox.run({ code: 'export default 1' })).ok).toBe(true)
    await sandbox.dispose()
    await isGone(pid)
  })
})

describe('a host that ends', () => {
  interface Left {
    pid: number
    socketPath: string
    supervisor: number
  }

  const src = join(import.meta.dirname, '../src/index.ts')
  const hooks = join(import.meta.dirname, 'ts-hooks.mjs')

  /**
   * A host process of its own, which prints what it started and then ends as
   * `ending` says.
   * @param ending
   * @param launcher what starts Node, if not this process itself
   */
  async function host(ending: string, launcher: string[] = []): Promise<{ left: Left, kill: () => void, said: Promise<unknown>, closed: Promise<number | null> }> {
    const code = `
      const { createSandbox } = await import(${JSON.stringify(src)})
      const sandbox = await createSandbox()
      const result = await sandbox.run({ code: 'export default 1' })
      if (!result.ok) throw new Error(result.error.message)
      const { pid, socket, dir } = sandbox.processes.process
      const socketPath = dir.path + '/' + socket
      console.log(JSON.stringify({ pid, socketPath }))
      await new Promise((resolve) => process.stdin.once('data', resolve))
      process.stdin.destroy()
      ${ending}
    `
    const [command, ...args] = [...launcher, process.execPath, '--import', hooks, '--input-type=module', '--eval', code]
    const proc = spawn(command!, args, { stdio: ['pipe', 'pipe', 'inherit'] })
    const closed = new Promise<number | null>((resolve) => {
      proc.once('exit', resolve)
    })
    const line = await new Promise<string>((resolve, reject) => {
      proc.stdout!.once('data', (data) => resolve(String(data)))
      proc.once('exit', () => reject(new Error('the host ended early')))
    })
    const { pid, socketPath } = JSON.parse(line) as Left
    const left = { pid, socketPath, supervisor: supervisorOf(socketPath) }
    // It goes on only now, so all it started could be seen.
    const said = new Promise<unknown>((resolve) => {
      proc.stdout!.once('data', resolve)
    })
    proc.stdin!.end('go')
    return { left, kill: () => proc.kill('SIGKILL'), said, closed }
  }

  async function nothingLeft({ pid, socketPath, supervisor }: Left): Promise<void> {
    await vi.waitFor(() => {
      expect(existsSync(join(socketPath, '../..'))).toBe(false)
      expect(runs(pid)).toBe(false)
      expect(runs(supervisor)).toBe(false)
    }, { timeout: 5_000, interval: 10 })
  }

  test('with dispose(): the process can end by itself and nothing is left', async () => {
    const { left, closed } = await host(`
      await sandbox.dispose()
      const { existsSync } = await import('node:fs')
      if (existsSync(sandbox.processes.process.dir.path)) process.exitCode = 9
    `)
    expect(await closed).toBe(0)
    await nothingLeft(left)
  })

  test.each([
    ['process.exit() without dispose()', 'process.exit(0)'],
    ['an uncaught exception', 'setTimeout(() => { throw new Error("expected by the test") })'],
  ])('%s', async (_name, ending) => {
    const { left, closed } = await host(ending)
    await closed
    await nothingLeft(left)
  })

  test('SIGKILL, in the middle of a run', async () => {
    const { left, kill, said, closed } = await host('await sandbox.run({ code: "await started(); while (true) {}", limits: { cpuTimeMs: 60000, wallTimeMs: 60000 }, globals: { started: () => console.log("started") } })')
    await said
    kill()
    await closed
    await nothingLeft(left)
  })

  test('process.exit() while no supervisor can be started', async () => {
    const { left, closed } = await host(`
      const { default: cp } = await import('node:child_process')
      setTimeout(() => {
        sandbox.processes.supervision.options.path = '/nowhere'
        process.kill(Number(cp.execFileSync('pgrep', ['-f', 'iso4-supervisor --dir ' + sandbox.processes.supervision.dir.path])), 'SIGKILL')
        setTimeout(() => process.exit(0), 300)
      }, 500)
    `)
    await closed
    await nothingLeft(left)
  })

  test('the end of a worker thread, while the process goes on', async () => {
    const { Worker } = await import('node:worker_threads')
    const mine = await createSandbox()
    const worker = new Worker(`
      import { parentPort } from 'node:worker_threads'
      const { createSandbox } = await import(${JSON.stringify(src)})
      const sandbox = await createSandbox()
      const result = await sandbox.run({ code: 'export default 1' })
      const { pid, socket, dir } = sandbox.processes.process
      const socketPath = dir.path + '/' + socket
      parentPort.postMessage({ ok: result.ok, pid, socketPath })
      setInterval(() => {}, 1000)
    `, { eval: true, execArgv: ['--import', hooks, '--input-type=module'] })
    const { ok, pid, socketPath } = await new Promise<Left & { ok: boolean }>((resolve, reject) => {
      worker.once('message', resolve)
      worker.once('error', reject)
    })
    expect(ok).toBe(true)
    const left = { pid, socketPath, supervisor: supervisorOf(socketPath) }
    await worker.terminate()
    await nothingLeft(left)
    expect((await mine.run({ code: 'export default 1' })).ok).toBe(true)
    await mine.dispose()
  })

  // In a container Node is often process 1, where orphans go.
  const alone = ['unshare', '--user', '--map-root-user', '--pid', '--fork', '--mount-proc', '--kill-child']
  const canIsolate = LINUX && (() => {
    try {
      execFileSync(alone[0]!, [...alone.slice(1), 'true'], { stdio: 'ignore' })
      return true
    } catch {
      return false
    }
  })()

  test.runIf(canIsolate && !TRACED)('Node as process 1: it starts, and dispose() leaves no process', async () => {
    const code = `
      const { readdirSync, existsSync } = await import('node:fs')
      const { createSandbox } = await import(${JSON.stringify(src)})
      if (process.pid !== 1) throw new Error('not process 1')
      for (let round = 0; round < 2; round++) {
        const sandbox = await createSandbox()
        const result = await sandbox.run({ code: 'export default 1' })
        if (!result.ok) throw new Error(result.error.message)
        await sandbox.dispose()
        if (existsSync(sandbox.processes.process.dir.path)) throw new Error('the directory is left')
      }
      await new Promise((resolve) => setTimeout(resolve, 100))
      console.log(readdirSync('/proc').filter((name) => Number(name) > 0).join())
    `
    const out = execFileSync(alone[0]!, [...alone.slice(1), process.execPath, '--import', hooks, '--input-type=module', '--eval', code], { encoding: 'utf8' })
    // Not even a dead one that nobody collected.
    expect(out.trim()).toBe('1')
  }, 20_000)

  test.runIf(canIsolate && !TRACED)('an app whose main process is process 1: the end of the starting worker with all its children ends nothing', async () => {
    const pool = await mkdtemp(join(dir, 'worker-'))
    const parentOf = `
      const { readFileSync, readdirSync } = require('node:fs')
      // The state, then the parent; the start time is the 20th.
      const stat = (pid) => {
        const line = readFileSync('/proc/' + pid + '/stat', 'latin1')
        return line.slice(line.lastIndexOf(')') + 2).split(' ')
      }
      const childrenOf = (parent) => readdirSync('/proc').filter((name) => {
        try {
          return Number(name) > 0 && stat(name)[1] === String(parent)
        } catch {
          // One that has just ended.
          return false
        }
      }).map(Number)
    `
    const worker = join(dir, 'worker.cjs')
    await writeFile(worker, `
      ${parentOf}
      const { spawnSync } = require('node:child_process')
      const { stdout } = spawnSync(process.env.PROGRAM, [
        '--dir', process.env.POOL, '--main-pid', '1', '--main-start', stat(1)[19], '--node-pid', String(process.pid),
        '--binary', '/nowhere/iso4-v8', '--warm-budget-bytes', '1', '--host-reserve-bytes', '0',
      ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
      process.send({ answer: stdout.split('\\n')[1], started: childrenOf(1).filter((pid) => pid !== process.pid) })
      setInterval(() => {}, 1000)
    `)
    const main = join(dir, 'main.cjs')
    await writeFile(main, `
      ${parentOf}
      const worker = require('node:child_process').fork(process.env.WORKER)
      worker.once('message', ({ answer, started }) => {
        for (const pid of [...childrenOf(worker.pid), worker.pid]) process.kill(pid, 'SIGKILL')
        worker.once('exit', () => setTimeout(() => {
          const left = started.map((pid) => ({ parent: stat(pid)[1], lives: stat(pid)[0] !== 'Z' }))
          console.log(JSON.stringify({ pid: process.pid, answer, left }))
          process.exit()
        }, 100))
      })
    `)
    const out = execFileSync(alone[0]!, [...alone.slice(1), process.execPath, main], {
      encoding: 'utf8',
      env: { ...process.env, PROGRAM: binary.resolveSupervisorBinary(), POOL: pool, WORKER: worker },
    })
    expect(JSON.parse(out)).toEqual({ pid: 1, answer: 'ready', left: [{ parent: '1', lives: true }] })
  }, 20_000)
})
