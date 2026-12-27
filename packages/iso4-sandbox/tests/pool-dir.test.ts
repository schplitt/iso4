/**
 * Another local user may put another directory in the place of the pool
 * directory. A second one of this user stands in for it here, and records
 * whatever it is sent.
 */

import type { Server } from 'node:net'
import { Buffer } from 'node:buffer'
import { spawnSync } from 'node:child_process'
import * as fs from 'node:fs'
import { existsSync, openSync, readFileSync, readdirSync, readlinkSync } from 'node:fs'
import { chmod, mkdir, mkdtemp, rename, rm, symlink, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import * as binary from '../src/binary.js'
import { createSandbox } from '../src/index.js'
import type { Sandbox } from '../src/index.js'
import { VERSION } from '../src/ipc.js'
import { PoolDir } from '../src/pool-dir.js'
import type { SupervisorOptions } from '../src/supervisor.js'
import { Supervisor } from '../src/supervisor.js'
import { processOf, socketPathOf, supervisorOf, supervisorPid } from './internals.js'

vi.mock('../src/binary.js', { spy: true })
vi.mock('node:fs', { spy: true })

const LINUX = process.platform === 'linux'
const TRACED = process.env['ISO4_TRACED'] !== undefined

let base: string
const servers: Server[] = []

beforeEach(async () => {
  base = await mkdtemp(join(tmpdir(), 'iso4-dir-'))
  vi.stubEnv('TMPDIR', base)
})

afterEach(async () => {
  vi.unstubAllEnvs()
  vi.mocked(binary.resolveSupervisorBinary).mockReset()
  vi.mocked(fs.statSync).mockReset()
  for (const server of servers.splice(0))
    server.close()
  await rm(base, { recursive: true, force: true })
})

interface Recorded {
  connections: number
  bytes: Buffer[]
}

async function record(path: string, onConnection?: () => void): Promise<Recorded> {
  const recorded: Recorded = { connections: 0, bytes: [] }
  const server = createServer((socket) => {
    recorded.connections++
    socket.on('data', (chunk) => recorded.bytes.push(chunk))
    socket.on('error', () => {})
    onConnection?.()
  })
  servers.push(server)
  await new Promise<void>((resolve) => {
    server.listen(path, resolve)
  })
  return recorded
}

/**
 * A directory that will take the place of `path`, looking like a running one.
 * @param path
 * @param mode
 */
async function standIn(path: string, mode = 0o700): Promise<{ swap: () => Promise<void>, expectUntouched: () => void }> {
  const theirs = `${path}.theirs`
  await mkdir(join(theirs, '1.1'), { recursive: true })
  await chmod(theirs, mode)
  const recorded = [await record(join(theirs, 'ctl.sock')), await record(join(theirs, '1.1/sock'))]
  await writeFile(join(theirs, 'mark'), 'theirs')
  return {
    swap: async () => {
      await rename(path, `${path}.away`)
      await rename(theirs, path)
    },
    expectUntouched: () => {
      expect(recorded).toEqual([{ connections: 0, bytes: [] }, { connections: 0, bytes: [] }])
      expect(readdirSync(path).sort()).toEqual(['1.1', 'ctl.sock', 'mark'])
      expect(readdirSync(join(path, '1.1'))).toEqual(['sock'])
      expect(readFileSync(join(path, 'mark'), 'utf8')).toBe('theirs')
    },
  }
}

/**
 * The start lines of a program that another member of the app has started.
 * @param dir
 * @param app
 */
function startLines(dir: string, app: string): string[] {
  const { stdout } = spawnSync(binary.resolveSupervisorBinary(), [
    '--dir',
    dir,
    '--app',
    app,
    '--binary',
    '/nowhere/iso4-v8',
    '--node-pid',
    String(process.pid),
    '--warm-budget-bytes',
    '1',
    '--host-reserve-bytes',
    '0',
  ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
  return stdout.trimEnd().split('\n')
}

function options(dir: PoolDir, path = binary.resolveSupervisorBinary()): SupervisorOptions {
  return { path, binaryPath: '/nowhere/iso4-v8', dir, warmBudgetBytes: 1, hostReserveBytes: 0 }
}

/**
 * Join the one that runs there, and leave it.
 * @param path
 * @param app
 */
async function endAt(path: string, app: string): Promise<void> {
  const dir = new PoolDir(path, app)
  const supervisor = await Supervisor.start(options(dir), undefined, { onWelcome: () => {}, onEvent: () => {} })
  await supervisor.leave()
  expect(dir.gone).toBe(true)
  dir.close()
}

async function program(name: string, body: string): Promise<string> {
  const path = join(base, name)
  await writeFile(path, `#!/bin/sh\n${body}\n`)
  await chmod(path, 0o755)
  return path
}

function dirOf(sandbox: Sandbox): string {
  return join(socketPathOf(sandbox), '../..')
}

async function expectRuns(sandbox: Sandbox): Promise<void> {
  expect((await sandbox.run({ code: 'export default 1' })).ok).toBe(true)
}

/**
 * Open files of this process that are this directory.
 * @param path
 */
function descriptorsOf(path: string): string[] {
  return readdirSync('/proc/self/fd').filter((fd) => {
    try {
      return readlinkSync(`/proc/self/fd/${fd}`).startsWith(path)
    } catch {
      return false
    }
  })
}

describe('another directory at the path before it is opened', () => {
  test('one with rights for others is not used', async () => {
    const path = join(base, 'd')
    await mkdir(path, { mode: 0o700 })
    const theirs = await standIn(path, 0o755)
    expect(startLines(path, 'a')).toEqual([VERSION, 'ready', `dir ${path}`, 'app a'])
    await theirs.swap()
    expect(() => new PoolDir(path, 'a')).toThrow(expect.objectContaining({
      code: 'ERR_CHILD_UNREACHABLE',
      message: expect.stringContaining('others have rights on it'),
    }))
    theirs.expectUntouched()
    await endAt(`${path}.away`, 'a')
  })

  test('a link is not followed', async () => {
    await mkdir(join(base, 'd'), { mode: 0o700 })
    await symlink('d', join(base, 'link'))
    expect(() => new PoolDir(join(base, 'link'), 'a')).toThrow('cannot use the pool directory')
  })

  test('that of another app of this user lets nobody in', async () => {
    const path = join(base, 'd')
    const other = join(base, 'other')
    await mkdir(path, { mode: 0o700 })
    await mkdir(other, { mode: 0o700 })
    expect(startLines(path, 'a')[1]).toBe('ready')
    expect(startLines(other, 'b')[1]).toBe('ready')
    await rename(path, `${path}.away`)
    await rename(other, path)
    const dir = new PoolDir(path, 'a')
    const onWelcome = vi.fn()
    const onEvent = vi.fn()
    await expect(Supervisor.start(options(dir), undefined, { onWelcome, onEvent })).rejects.toMatchObject({
      code: 'ERR_CHILD_UNREACHABLE',
      message: expect.stringContaining('has another app: b'),
    })
    expect(onWelcome).not.toHaveBeenCalled()
    expect(onEvent).not.toHaveBeenCalled()
    dir.close()
    await endAt(path, 'b')
    await endAt(`${path}.away`, 'a')
  })
})

describe.runIf(LINUX && !TRACED)('another directory at the path later on', () => {
  test('before the first connection', async () => {
    const path = join(base, 'd')
    await mkdir(path, { mode: 0o700 })
    const theirs = await standIn(path)
    const asked = Promise.withResolvers<void>()
    const ours = await record(join(path, 'ctl.sock'), asked.resolve)
    const dir = new PoolDir(path, 'a')
    // The program itself puts it there, before the host hears that one runs.
    const swaps = await program('swaps', [
      `mv '${path}' '${path}.away' && mv '${path}.theirs' '${path}'`,
      `echo ${VERSION}; echo running; echo "dir $2"`,
    ].join('\n'))
    Supervisor.start(options(dir, swaps), undefined, { onWelcome: () => {}, onEvent: () => {} }).catch(() => {})
    await asked.promise
    await vi.waitFor(() => expect(Buffer.concat(ours.bytes).toString('latin1')).toContain(VERSION))
    theirs.expectUntouched()
    dir.close()
  })

  test('before a later connection to the sandbox process', async () => {
    const sandbox = await createSandbox()
    const theirs = await standIn(dirOf(sandbox))
    await expectRuns(sandbox)
    await theirs.swap()
    const { process: runtime } = (sandbox as unknown as { processes: { process: { leaveStats: () => Promise<void> } } }).processes
    await runtime.leaveStats()
    expect((await sandbox.stats()).rssBytes).toBeGreaterThan(0)
    await expectRuns(sandbox)
    theirs.expectUntouched()
    await sandbox.dispose()
  })

  test('before the next supervisor starts', async () => {
    const sandbox = await createSandbox()
    const path = dirOf(sandbox)
    const theirs = await standIn(path)
    const { pid } = processOf(sandbox)
    const supervisor = supervisorPid(sandbox)
    await theirs.swap()
    process.kill(supervisor, 'SIGKILL')
    await vi.waitFor(() => expect(supervisorOf(socketPathOf(sandbox))).not.toBe(supervisor), { timeout: 5_000, interval: 10 })
    await expectRuns(sandbox)
    expect(processOf(sandbox).pid).toBe(pid)
    theirs.expectUntouched()
    await sandbox.dispose()
    expect(existsSync(`${path}.away`)).toBe(false)
    theirs.expectUntouched()
  })

  test('before the end', async () => {
    const sandbox = await createSandbox()
    const path = dirOf(sandbox)
    const theirs = await standIn(path)
    await theirs.swap()
    await sandbox.dispose()
    theirs.expectUntouched()
    // The own one is found where it is now.
    expect(existsSync(`${path}.away`)).toBe(false)
    expect(processOf(sandbox).running()).toBe(false)
  })

  test('before the end, with no supervisor left to clean up', async () => {
    const link = join(base, 'link')
    await symlink(binary.resolveSupervisorBinary(), link)
    vi.mocked(binary.resolveSupervisorBinary).mockReturnValue(link)
    const sandbox = await createSandbox()
    const path = dirOf(sandbox)
    const theirs = await standIn(path)
    await theirs.swap()
    const supervisor = supervisorPid(sandbox)
    await rm(link)
    process.kill(supervisor, 'SIGKILL')
    await sandbox.dispose()
    theirs.expectUntouched()
    expect(existsSync(`${path}.away`)).toBe(false)
    await vi.waitFor(() => expect(processOf(sandbox).running()).toBe(false), { timeout: 2_000, interval: 5 })
  })
})

describe.runIf(LINUX && !TRACED)('the open directory', () => {
  test('is closed once, and no other program gets it', async () => {
    const sandbox = await createSandbox()
    const path = dirOf(sandbox)
    const [fd, ...more] = descriptorsOf(path)
    expect(fd).toBeDefined()
    expect(more).toEqual([])
    const { stdout } = spawnSync('ls', ['-l', '/proc/self/fd'], { encoding: 'utf8' })
    expect(stdout).toContain('/proc/')
    expect(stdout).not.toContain(path)
    for (const pid of [supervisorPid(sandbox), processOf(sandbox).pid]) {
      const open = readdirSync(`/proc/${pid}/fd`).map((name) => readlinkSync(`/proc/${pid}/fd/${name}`))
      expect(open).not.toContain(path)
      expect(readlinkSync(`/proc/${pid}/cwd`)).toBe(path)
    }
    await sandbox.dispose()
    expect(descriptorsOf(path)).toEqual([])
    // Its number may be another file's from now on.
    const reused = openSync('/dev/null', 'r')
    expect(String(reused)).toBe(fd)
    const { dir } = (sandbox as unknown as { processes: { supervision: { dir: PoolDir } } }).processes.supervision
    dir.close()
    expect(readlinkSync(`/proc/self/fd/${reused}`)).toBe('/dev/null')
    fs.closeSync(reused)
    expect(() => dir.at('ctl.sock')).toThrow('closed')
    expect(dir.gone).toBe(true)
  })

  test('the path is used where /proc does not help', async () => {
    const { statSync } = await vi.importActual<typeof fs>('node:fs')
    vi.mocked(fs.statSync).mockImplementation(((path: string, ...rest: []) => {
      if (path.startsWith('/proc/self/fd'))
        throw new Error('no /proc')
      return statSync(path, ...rest)
    }) as typeof statSync)
    const sandbox = await createSandbox()
    const path = dirOf(sandbox)
    const { socketPath } = (sandbox as unknown as { processes: { process: { socketPath: string } } }).processes.process
    expect(socketPath).toBe(socketPathOf(sandbox))
    expect(readFileSync(`/proc/${supervisorPid(sandbox)}/cmdline`, 'utf8')).not.toContain('--by-descriptor')
    await expectRuns(sandbox)
    await sandbox.dispose()
    expect(existsSync(path)).toBe(false)
  })

  test('works where others may replace it', async () => {
    await chmod(base, 0o777)
    const sandbox = await createSandbox()
    await expectRuns(sandbox)
    await sandbox.dispose()
    expect(readdirSync(base)).toEqual([])
  })
})
