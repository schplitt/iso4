/**
 * The program that keeps the sandbox process: what a broken install looks
 * like, what it inherits, and that nothing is left behind however the host ends.
 */

import type { SpawnOptions } from 'node:child_process'
import { execFileSync, spawn } from 'node:child_process'
import { existsSync, readdirSync, readlinkSync } from 'node:fs'
import { chmod, mkdtemp, rm, symlink, writeFile } from 'node:fs/promises'
import { createConnection, createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { afterAll, afterEach, beforeAll, describe, expect, test, vi } from 'vitest'
import * as binary from '../src/binary.js'
import { createSandbox } from '../src/index.js'
import { processOf, socketPathOf } from './internals.js'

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
 * The supervisor whose pool directory holds this socket.
 * @param socketPath
 */
function supervisorPid(socketPath: string): number {
  const pool = join(socketPath, '../..')
  const lines = execFileSync('ps', ['-axww', '-o', 'pid=,args='], { encoding: 'utf8' }).split('\n')
  const line = lines.find((entry) => entry.includes('iso4-supervisor --dir ') && entry.includes(pool))
  expect(line).toBeDefined()
  return Number.parseInt(line!, 10)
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

  test('a program that ends without a word', async () => {
    await expect(withSupervisor(await program('silent', 'exit 1'))).rejects.toMatchObject({
      code: 'ERR_CHILD_UNREACHABLE',
      message: expect.stringContaining('ended without saying why'),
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
      for (const pid of [supervisorPid(socketPathOf(sandbox)), processOf(sandbox).pid]) {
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
      const { pid, socketPath } = sandbox.runtime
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
    const left = { pid, socketPath, supervisor: supervisorPid(socketPath) }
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
      if (existsSync(sandbox.dir)) process.exitCode = 9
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

  test('the end of a worker thread, while the process goes on', async () => {
    const { Worker } = await import('node:worker_threads')
    const mine = await createSandbox()
    const worker = new Worker(`
      import { parentPort } from 'node:worker_threads'
      const { createSandbox } = await import(${JSON.stringify(src)})
      const sandbox = await createSandbox()
      const result = await sandbox.run({ code: 'export default 1' })
      const { pid, socketPath } = sandbox.runtime
      parentPort.postMessage({ ok: result.ok, pid, socketPath })
      setInterval(() => {}, 1000)
    `, { eval: true, execArgv: ['--import', hooks, '--input-type=module'] })
    const { ok, pid, socketPath } = await new Promise<Left & { ok: boolean }>((resolve, reject) => {
      worker.once('message', resolve)
      worker.once('error', reject)
    })
    expect(ok).toBe(true)
    const left = { pid, socketPath, supervisor: supervisorPid(socketPath) }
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
        if (existsSync(sandbox.dir)) throw new Error('the directory is left')
      }
      await new Promise((resolve) => setTimeout(resolve, 100))
      console.log(readdirSync('/proc').filter((name) => Number(name) > 0).join())
    `
    const out = execFileSync(alone[0]!, [...alone.slice(1), process.execPath, '--import', hooks, '--input-type=module', '--eval', code], { encoding: 'utf8' })
    // Not even a dead one that nobody collected.
    expect(out.trim()).toBe('1')
  }, 20_000)
})
