/**
 * All sandbox objects of one app use one backend: one supervisor and one
 * sandbox process. This test process is such an app, with the real programs.
 */

import type { ChildProcess } from 'node:child_process'
import { Buffer } from 'node:buffer'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { existsSync, realpathSync } from 'node:fs'
import { chmod, mkdir, mkdtemp, readFile, readdir, rename, rm, symlink, writeFile } from 'node:fs/promises'
import type { Socket } from 'node:net'
import { createConnection, createServer } from 'node:net'
import { basename, dirname, join } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import * as binary from '../src/binary.js'
import { createSandbox } from '../src/index.js'
import type { HostGlobals, Sandbox, SandboxOptions } from '../src/index.js'
import { FrameReader, VERSION, decodeJoinAnswer, decodeSupervisorEvent, encodeJoin } from '../src/ipc.js'
import type { JoinAnswer } from '../src/ipc.js'
import { clientsOf, connectionsOf, processOf, socketPathOf } from './internals.js'

vi.mock('../src/binary.js', { spy: true })

const realProgram = binary.resolveSupervisorBinary()

const LINUX = process.platform === 'linux'
// strace stands between the supervisor and its process (scripts/check-child-syscalls.sh).
const TRACED = process.env['ISO4_TRACED'] !== undefined
const MB = 1024 * 1024

let root: string
/**
 * The temporary directory of the app, with nothing in it but its backends.
 */
let base: string
let supervisorProgram: string
let sandboxes: Sandbox[]
const argv = [...process.argv]

beforeEach(async () => {
  // The one of macOS is too long for the sockets.
  root = realpathSync(await mkdtemp('/tmp/iso4-shared-'))
  base = join(root, 't')
  await mkdir(base)
  vi.stubEnv('TMPDIR', base)
  vi.stubEnv('ISO4_PRIVATE_BACKEND', undefined)
  // Only a link to the real one, so that it can be taken away.
  supervisorProgram = join(root, 'supervisor')
  await symlink(realProgram, supervisorProgram)
  vi.mocked(binary.resolveSupervisorBinary).mockImplementation(() => supervisorProgram)
  sandboxes = []
})

afterEach(async () => {
  process.argv.splice(0, process.argv.length, ...argv)
  await Promise.all(sandboxes.map((sandbox) => sandbox.dispose()))
  vi.restoreAllMocks()
  try {
    // Of a backend that nobody joined, within 10 s.
    await vi.waitFor(async () => {
      expect(await readdir(base)).toEqual([])
      expect(supervisors()).toEqual([])
    }, { timeout: 12_000, interval: 20 })
  } finally {
    vi.unstubAllEnvs()
    await rm(root, { recursive: true, force: true })
  }
})

async function create(options?: SandboxOptions): Promise<Sandbox> {
  const sandbox = await createSandbox(options)
  sandboxes.push(sandbox)
  return sandbox
}

function dirOf(sandbox: Sandbox): string {
  return dirname(dirname(socketPathOf(sandbox)))
}

/**
 * All that run for {@link base}, however they were started.
 */
function supervisors(): number[] {
  return execFileSync('ps', ['-axww', '-o', 'pid=,args='], { encoding: 'utf8' }).split('\n').filter((line) => line.includes(' --node-pid ') && (line.includes(` --shared-in ${base} `) || line.includes(` --dir ${base}/`))).map((line) => Number.parseInt(line, 10))
}

function supervisor(): number {
  const all = supervisors()
  expect(all).toHaveLength(1)
  return all[0]!
}

function runs(pid: number): boolean {
  try {
    return process.kill(pid, 0)
  } catch {
    return false
  }
}

async function anotherSupervisor(old: number): Promise<number> {
  return vi.waitFor(() => {
    const pid = supervisor()
    expect(pid).not.toBe(old)
    return pid
  }, { timeout: 5_000, interval: 10 })
}

async function expectRuns(sandbox: Sandbox): Promise<void> {
  expect(await sandbox.run({ code: 'export default 1' })).toMatchObject({ ok: true })
}

const COUNTER = { id: 'counter', code: 'let n = 0; export const count = () => ++n' }

async function program(name: string, body: string): Promise<string> {
  const path = join(root, name)
  await writeFile(path, `#!/bin/sh\n${body}\n`)
  await chmod(path, 0o755)
  return path
}

/**
 * A run that waits until `open` is called.
 * @param sandbox
 */
async function held(sandbox: Sandbox): Promise<{ open: () => void, result: Promise<unknown> }> {
  const gate = Promise.withResolvers<void>()
  const started = Promise.withResolvers<void>()
  const result = sandbox.run({
    code: 'await hold(); export default 1',
    globals: {
      hold: () => {
        started.resolve()
        return gate.promise
      },
    },
  })
  await started.promise
  return { open: gate.resolve, result }
}

/**
 * The last member leaves, and its supervisor dies right after it has removed
 * its socket, with its process still there.
 * @param sandbox
 */
async function leaveAsItDies(sandbox: Sandbox): Promise<{ left: Promise<void> }> {
  const { pid } = processOf(sandbox)
  const { supervision } = (sandbox as unknown as { processes: { supervision: { stopped: boolean } } }).processes
  const socket = join(dirOf(sandbox), 'ctl.sock')
  const old = supervisor()
  process.kill(old, 'SIGSTOP')
  try {
    const left = sandbox.dispose()
    await vi.waitFor(() => expect(supervision.stopped).toBe(true), { timeout: 5_000, interval: 5 })
    await rm(socket)
    expect(runs(pid)).toBe(true)
    return { left }
  } finally {
    // A stopped one would hold up the cleanup too.
    process.kill(old, 'SIGKILL')
  }
}

interface RawMember {
  socket: Socket
  answer: JoinAnswer
  reader: FrameReader
}

/**
 * Join as a host does, without a sandbox.
 * @param dir
 * @param version
 */
async function rawJoin(dir: string, version = VERSION): Promise<RawMember> {
  const socket = createConnection(join(dir, 'ctl.sock'))
  const reader = new FrameReader()
  socket.on('data', (chunk) => reader.push(chunk))
  socket.on('error', () => {})
  socket.once('close', () => reader.close())
  const frame = encodeJoin(basename(dir))
  socket.write(Buffer.from(frame.toString('latin1').replace(VERSION, version), 'latin1'))
  const { messageType, payload } = await reader.readFrame()
  return { socket, reader, answer: decodeJoinAnswer(messageType, payload) }
}

/**
 * `Refused`, as a supervisor of this version sends it.
 * @param version
 */
function refusal(version: string): Buffer {
  const text = Buffer.alloc(4 + version.length)
  text.writeUInt32BE(version.length)
  text.write(version, 4)
  const payload = Buffer.concat([Buffer.from([5]), text, Buffer.from([0]), text])
  const length = Buffer.alloc(4)
  length.writeUInt32BE(payload.byteLength)
  return Buffer.concat([length, payload])
}

/**
 * How many system call filters a process has.
 * @param pid
 */
async function filters(pid: number): Promise<number> {
  return Number(/^Seccomp_filters:\s*(\d+)$/m.exec(await readFile(`/proc/${pid}/status`, 'utf8'))![1])
}

/**
 * The start lines of a supervisor that this process starts itself.
 * @param path
 * @param place
 * @param sandboxProgram
 */
function rawStart(path: string, place: string[], sandboxProgram = '/nowhere/iso4-v8'): string[] {
  const { stdout } = spawnSync(path, [
    ...place,
    '--binary',
    sandboxProgram,
    '--node-pid',
    String(process.pid),
    '--warm-budget-bytes',
    String(300 * MB),
    '--host-reserve-bytes',
    '0',
  ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
  return stdout.trimEnd().split('\n')
}

function inThisApp(): string[] {
  return ['--shared-in', base, ...LINUX ? ['--by-descriptor'] : [], '--script', process.argv[1]!, ...process.connected ? ['--connected'] : []]
}

describe('two sandboxes of one process', () => {
  test('share one supervisor, one sandbox process and its warm copies', async () => {
    const first = await create()
    const second = await create()
    expect(processOf(second).pid).toBe(processOf(first).pid)
    expect(dirOf(second)).toBe(dirOf(first))
    supervisor()
    const one = await first.prepare(COUNTER)
    const two = await second.prepare(COUNTER)
    expect(await one.call({ export: 'count' })).toMatchObject({ value: 1 })
    expect(await two.call({ export: 'count' })).toMatchObject({ value: 2 })
  })

  test('that start at once share too', async () => {
    const all = await Promise.all(Array.from({ length: 4 }, () => create()))
    expect(new Set(all.map((sandbox) => processOf(sandbox).pid)).size).toBe(1)
    supervisor()
    await Promise.all(all.map(expectRuns))
  })

  test('the first leaves and the second goes on; with the last one nothing is left', async () => {
    const first = await create()
    const second = await create()
    const { pid } = processOf(first)
    const dir = dirOf(first)
    const keeper = supervisor()
    const prefix = await second.prepare(COUNTER)
    await prefix.call({ export: 'count' })
    const run = await held(second)
    await first.dispose()
    expect(existsSync(dir)).toBe(true)
    run.open()
    expect(await run.result).toMatchObject({ ok: true })
    expect(await prefix.call({ export: 'count' })).toMatchObject({ value: 2 })
    expect(processOf(second).pid).toBe(pid)
    expect(supervisor()).toBe(keeper)
    await second.dispose()
    expect(existsSync(dir)).toBe(false)
    await vi.waitFor(() => expect([pid, keeper].filter(runs)).toEqual([]), { timeout: 2_000, interval: 5 })
  })

  test('Request and Response work in a warm copy that the other one made', async () => {
    const code = `
      let n = 0
      export default async (request) => new Response(kept.headers.get('x') + ' ' + await request.text(), { headers: { n: String(++n) } })
    `
    const answers: Response[] = []
    for (const body of ['one', 'two']) {
      const sandbox = await create()
      const prefix = await sandbox.prepare({ id: 'p', code, globals: { kept: { kind: 'data', value: new Response(null, { headers: { x: 'kept' } }) } } })
      const result = await prefix.call({ export: 'default', args: [new Request('http://a/', { method: 'POST', body })] })
      expect(result).toMatchObject({ ok: true })
      answers.push((result as { value: Response }).value)
    }
    expect(answers.map((answer) => answer.headers.get('n'))).toEqual(['1', '2'])
    expect(await Promise.all(answers.map((answer) => answer.text()))).toEqual(['kept one', 'kept two'])
  })

  test('ISO4_PRIVATE_BACKEND keeps them apart', async () => {
    const first = await create()
    vi.stubEnv('ISO4_PRIVATE_BACKEND', '1')
    const second = await create()
    expect(processOf(second).pid).not.toBe(processOf(first).pid)
    expect(basename(dirOf(second))).toMatch(/^iso4-v8-/)
  })
})

describe('settings', () => {
  test('another value is a TypeError that names both, and changes nothing', async () => {
    const other = join(root, 'other-v8')
    await symlink(binary.resolveRuntimeBinary(), other)
    const first = await create({ memoryBudgetMb: 300.3, hostReserveMb: 64 })
    const { pid } = processOf(first)
    const keeper = supervisor()
    for (const [options, wanted, running] of [
      [{ memoryBudgetMb: 512 }, 'memoryBudgetMb is 512,', 'runs with 300.3.'],
      [{ hostReserveMb: 0 }, 'hostReserveMb is 0,', 'runs with 64.'],
      [{ binaryPath: '/bin/sh' }, 'binaryPath is /bin/sh,', `runs with ${realpathSync(other)}.`],
    ] as const) {
      const error = await createSandbox(options).catch((reason: unknown) => reason)
      expect(error).toBeInstanceOf(TypeError)
      expect((error as Error).message).toContain(wanted)
      expect((error as Error).message).toContain(running)
    }
    await expectRuns(first)
    expect([processOf(first).pid, supervisor()]).toEqual([pid, keeper])
    // The same values, one of them by another path, are none.
    const same = await create({ memoryBudgetMb: 300.3, hostReserveMb: 64, binaryPath: other })
    expect(processOf(same).pid).toBe(pid)
  })

  test('what is left out is taken over', async () => {
    const stderr = vi.spyOn(process.stderr, 'write').mockReturnValue(true)
    await create({ memoryBudgetMb: 300, hostReserveMb: 64 })
    const second = await create({ maxConcurrentRuns: 3, memoryMb: 128 })
    expect((await second.stats()).budgetBytes).toBe(300 * MB)
    expect(stderr.mock.calls.join('')).toContain('300 MB memory budget')
  })

  test('a running backend of another version is refused, and nothing of it is touched', async () => {
    const lines = rawStart(realProgram, inThisApp())
    expect(lines[1]).toBe('ready')
    const dir = lines[2]!.slice('dir '.length)
    const member = await rawJoin(dir)
    // From here on it answers as another version does.
    const socket = join(dir, 'ctl.sock')
    await rename(socket, `${socket}.away`)
    const other = createServer((asked) => {
      asked.on('error', () => {})
      asked.once('data', () => asked.end(refusal('9.9.9')))
    })
    await new Promise<void>((resolve) => {
      other.listen(socket, resolve)
    })
    const before = supervisor()
    await expect(createSandbox()).rejects.toMatchObject({
      code: 'ERR_VERSION_MISMATCH',
      message: expect.stringMatching(new RegExp(`${VERSION.replaceAll('.', '\\.')}.*9\\.9\\.9`)),
    })
    expect(supervisor()).toBe(before)
    expect(member.socket.closed).toBe(false)
    await new Promise((resolve) => {
      other.close(resolve)
    })
    await rename(`${socket}.away`, socket)
    member.socket.destroy()
  })

  test.runIf(LINUX).each([
    ['on', undefined, '1'],
    ['off', '1', undefined],
  ] as const)('the OS sandbox that is %s stays so, and who wants it otherwise gets a TypeError', async (_name, own, others) => {
    vi.stubEnv('ISO4_NO_OS_SANDBOX', own)
    const sandbox = await create()
    // Also for this one it counts no more what the variable says later.
    vi.stubEnv('ISO4_NO_OS_SANDBOX', others)
    const refused = async (): Promise<void> => {
      const error = await createSandbox().catch((reason: unknown) => reason)
      expect(error).toBeInstanceOf(TypeError)
      expect((error as Error).message).toContain('ISO4_NO_OS_SANDBOX')
      expect((error as Error).message).toContain(own === '1' ? 'runs with it off' : 'runs with it on')
    }
    await refused()
    const old = supervisor()
    process.kill(old, 'SIGKILL')
    await anotherSupervisor(old)
    await expectRuns(sandbox)
    await refused()
    const { pid, kill } = processOf(sandbox)
    for (const next of [false, true]) {
      if (next) {
        kill('SIGKILL')
        await vi.waitFor(() => expect(processOf(sandbox).pid).not.toBe(pid), { timeout: 5_000, interval: 10 })
        await expectRuns(sandbox)
      }
      if (!TRACED)
        expect(await filters(processOf(sandbox).pid) > await filters(process.pid)).toBe(own !== '1')
    }
    vi.stubEnv('ISO4_NO_OS_SANDBOX', own)
    expect(processOf(await create()).pid).toBe(processOf(sandbox).pid)
  })
})

describe('a crash', () => {
  test('of the supervisor: both go on, with one new supervisor', async () => {
    const both = [await create(), await create()]
    const { pid } = processOf(both[0]!)
    const prefixes = await Promise.all(both.map((sandbox) => sandbox.prepare(COUNTER)))
    const held_ = await Promise.all(both.map(held))
    let old = supervisor()
    for (let round = 0; round < 3; round++) {
      process.kill(old, 'SIGKILL')
      await Promise.all(both.map(expectRuns))
      old = await anotherSupervisor(old)
    }
    for (const { open, result } of held_) {
      open()
      expect(await result).toMatchObject({ ok: true })
    }
    expect(await prefixes[0]!.call({ export: 'count' })).toMatchObject({ value: 1 })
    expect(await prefixes[1]!.call({ export: 'count' })).toMatchObject({ value: 2 })
    if (!TRACED)
      expect(both.map((sandbox) => processOf(sandbox).pid)).toEqual([pid, pid])
    // Both are members of it.
    await both[0]!.dispose()
    await expectRuns(both[1]!)
    expect(supervisor()).toBe(old)
  })

  test('of the supervisor: a link in binaryPath that leads elsewhere by then costs no running call, shared or not', async () => {
    const link = join(root, 'current-v8')
    await symlink(binary.resolveRuntimeBinary(), link)
    const shared = await create({ binaryPath: link })
    expect(basename(dirOf(shared))).not.toMatch(/^iso4-v8-/)
    vi.stubEnv('ISO4_PRIVATE_BACKEND', '1')
    const both = [shared, await create({ binaryPath: link })]
    const pids = both.map((sandbox) => processOf(sandbox).pid)
    expect(new Set(pids).size).toBe(2)
    const calls = await Promise.all(both.map(held))
    await rm(link)
    await symlink('/bin/sh', link)
    const old = supervisors()
    expect(old).toHaveLength(2)
    for (const pid of old)
      process.kill(pid, 'SIGKILL')
    // A supervisor that nobody joined ends its process within 10 s.
    await new Promise((resolve) => {
      setTimeout(resolve, 12_000)
    })
    for (const { open } of calls)
      open()
    expect(await Promise.allSettled(calls.map(({ result }) => result))).toMatchObject([
      { status: 'fulfilled', value: { ok: true } },
      { status: 'fulfilled', value: { ok: true } },
    ])
    if (!TRACED)
      expect(both.map((sandbox) => processOf(sandbox).pid)).toEqual(pids)
  }, 30_000)

  test('of the supervisor: the next one keeps the settings, whoever starts it', async () => {
    const options = { memoryBudgetMb: 400, hostReserveMb: 64 }
    const first = await create(options)
    const { pid } = processOf(first)
    await rename(supervisorProgram, `${supervisorProgram}.away`)
    process.kill(supervisor(), 'SIGKILL')
    // With numbers of its own, as a member does that has set none.
    const place = ['--dir', dirOf(first), '--app', basename(dirOf(first))]
    await vi.waitFor(() => expect(rawStart(realProgram, place, binary.resolveRuntimeBinary())[1]).toBe('ready'), { timeout: 2_000, interval: 20 })
    const other = await rawJoin(dirOf(first))
    expect(other.answer).toMatchObject({ warmBudgetBytes: 400 * MB, hostReserveBytes: 64 * MB })
    await rename(`${supervisorProgram}.away`, supervisorProgram)
    const second = await create(options)
    expect((await second.stats()).budgetBytes).toBe(400 * MB)
    if (!TRACED)
      expect(processOf(second).pid).toBe(pid)
    other.socket.destroy()
  })

  test('of the supervisor, while one leaves: the other loses nothing', async () => {
    const both = [await create(), await create()]
    const run = await held(both[1]!)
    const { pid } = processOf(both[1]!)
    const old = supervisor()
    process.kill(old, 'SIGKILL')
    await both[0]!.dispose()
    await anotherSupervisor(old)
    run.open()
    expect(await run.result).toMatchObject({ ok: true })
    if (!TRACED)
      expect(processOf(both[1]!).pid).toBe(pid)
  })

  test('of the supervisor, right before the last one leaves: nothing is left', async () => {
    const sandbox = await create()
    const { pid } = processOf(sandbox)
    process.kill(supervisor(), 'SIGKILL')
    await sandbox.dispose()
    expect(await readdir(base)).toEqual([])
    await vi.waitFor(() => expect(runs(pid)).toBe(false), { timeout: 2_000, interval: 5 })
  })

  test('of the supervisor, while it ends with the last one: nothing is left', async () => {
    const sandbox = await create()
    const { pid } = processOf(sandbox)
    const { left } = await leaveAsItDies(sandbox)
    await left
    expect(await readdir(base)).toEqual([])
    await vi.waitFor(() => expect(runs(pid)).toBe(false), { timeout: 2_000, interval: 5 })
  })

  test('of the supervisor, while it ends with the last one, and the next one has no member: nothing is left', async () => {
    const sandbox = await create({ memoryBudgetMb: 400 })
    const { pid } = processOf(sandbox)
    const { left } = await leaveAsItDies(sandbox)
    const { supervision } = (sandbox as unknown as { processes: { supervision: { supervisor: unknown } } }).processes
    // From here on it looks for the socket.
    await vi.waitFor(() => expect(supervision.supervisor).toBeUndefined(), { timeout: 5_000, interval: 5 })
    await expect(create({ memoryBudgetMb: 500 })).rejects.toThrow('memoryBudgetMb is 500,')
    await left
    expect(await readdir(base)).toEqual([])
    await vi.waitFor(() => expect(runs(pid)).toBe(false), { timeout: 2_000, interval: 5 })
  })

  test('that did not happen: when all leave at once, nobody starts another supervisor', async () => {
    const starts = join(root, 'starts')
    const path = await program('counted', `echo >> '${starts}'; exec '${realProgram}' "$@"`)
    vi.mocked(binary.resolveSupervisorBinary).mockImplementation(() => path)
    for (let round = 0; round < 10; round++) {
      const both = [await create(), await create()]
      await Promise.all(both.map((sandbox) => sandbox.dispose()))
      expect(await readdir(base)).toEqual([])
    }
    expect(await readFile(starts, 'utf8')).toBe('\n'.repeat(20))
  })

  test('of the sandbox process: both get the next one', async () => {
    const both = [await create(), await create()]
    const prefixes = await Promise.all(both.map((sandbox) => sandbox.prepare(COUNTER)))
    const running = await Promise.all(both.map(held))
    const { pid, kill } = processOf(both[0]!)
    kill('SIGKILL')
    for (const { result } of running)
      expect(await result).toMatchObject({ ok: false, error: { code: 'ERR_CHILD_CRASHED' } })
    expect(await prefixes[0]!.call({ export: 'count' })).toMatchObject({ value: 1 })
    expect(await prefixes[1]!.call({ export: 'count' })).toMatchObject({ value: 2 })
    expect(processOf(both[0]!).pid).not.toBe(pid)
    expect(processOf(both[1]!).pid).toBe(processOf(both[0]!).pid)
  })

  test('a start that failed before the present process is not told to who joins later', async () => {
    const starts = join(root, 'starts')
    const path = await program('second-fails', [
      `echo >> '${starts}'`,
      `[ "$(wc -l < '${starts}')" -eq 2 ] && exit 1`,
      `exec '${binary.resolveRuntimeBinary()}' "$@"`,
    ].join('\n'))
    const sandbox = await create({ binaryPath: path })
    const { pid, kill } = processOf(sandbox)
    kill('SIGKILL')
    await vi.waitFor(() => {
      expect(processOf(sandbox).pid).not.toBe(pid)
    }, { timeout: 5_000, interval: 10 })
    await expectRuns(sandbox)
    expect(processOf(sandbox).pid).not.toBe(pid)
    expect(await readFile(starts, 'utf8')).toBe('\n'.repeat(3))
    const { answer, reader, socket } = await rawJoin(dirOf(sandbox))
    expect(answer.type).toBe('welcome')
    const next = await reader.readFrame()
    expect(decodeSupervisorEvent(next.messageType, next.payload)).toMatchObject({ type: 'ready', pid: processOf(sandbox).pid })
    socket.destroy()
  })
})

describe('another secret after a crash', () => {
  const code = `
    let n = 0
    export default async (request) => new Response(kept.headers.get('x') + ' ' + await request.text(), { headers: { n: String(++n) } })
  `

  test.each([
    ['in the same directory, where the old process is ended', false],
    ['in a new directory', true],
  ])('%s', async (_name, removed) => {
    const sandbox = await create()
    const globals: HostGlobals = { kept: { kind: 'data', value: new Response(null, { headers: { x: 'kept' } }) } }
    const prefix = await sandbox.prepare({ id: 'p', code, globals })
    const call = async (body: string): Promise<unknown> => {
      const result = await prefix.call({ export: 'default', args: [new Request('http://a/', { method: 'POST', body })] })
      return result.ok ? (result.value as Response).text() : result.error
    }
    expect(await call('one')).toBe('kept one')
    const { supervision } = (sandbox as unknown as { processes: { supervision: { secret: Uint8Array } } }).processes
    const { secret } = supervision
    const { pid } = processOf(sandbox)
    const oldConnections = connectionsOf(sandbox).connections.map(({ client }) => client)
    expect(oldConnections).toHaveLength(1)
    const dir = dirOf(sandbox)

    await rename(supervisorProgram, `${supervisorProgram}.away`)
    process.kill(supervisor(), 'SIGKILL')
    if (removed) {
      process.kill(pid, 'SIGKILL')
      await rm(dir, { recursive: true })
    } else {
      await rm(join(dir, 'token'), { force: true })
    }
    const place = removed ? inThisApp() : ['--dir', dir, '--app', basename(dir)]
    await vi.waitFor(() => expect(rawStart(realProgram, place, binary.resolveRuntimeBinary())[1]).toBe('ready'), { timeout: 2_000, interval: 20 })
    expect(runs(pid)).toBe(false)
    const other = await rawJoin(dir)
    const drawn = Buffer.from((other.answer as { secret: Uint8Array }).secret)
    expect(drawn).not.toEqual(Buffer.from(secret))
    await rename(`${supervisorProgram}.away`, supervisorProgram)
    await vi.waitFor(() => expect(Buffer.from(supervision.secret)).toEqual(drawn), { timeout: 5_000, interval: 10 })
    expect(await call('two')).toBe('kept two')
    expect(processOf(sandbox).pid).not.toBe(pid)
    expect(oldConnections.map((client) => client.usable)).toEqual([false])
    // Who joins now shares with it.
    expect(processOf(await create()).pid).toBe(processOf(sandbox).pid)
    other.socket.destroy()
  })
})

test('a new sandbox that comes first after the secret is lost gets a new process', async () => {
  const code = `
    let n = 0
    export default (request) => [request instanceof Request, ++n, Object.getOwnPropertyNames(request).filter((key) => key.startsWith('__'))]
  `
  const call = async (sandbox: Sandbox): Promise<unknown> => {
    const prefix = await sandbox.prepare({ id: 'p', code })
    return prefix.call({ export: 'default', args: [new Request('http://a/')] })
  }
  const first = await create()
  expect(await call(first)).toMatchObject({ value: [true, 1, []] })
  const { pid } = processOf(first)
  // The first one cannot come back before the new one has called.
  await rename(supervisorProgram, `${supervisorProgram}.away`)
  process.kill(supervisor(), 'SIGKILL')
  await rm(join(dirOf(first), 'token'))
  vi.mocked(binary.resolveSupervisorBinary).mockImplementation(() => realProgram)
  const second = await create()
  expect(await call(second)).toMatchObject({ value: [true, 1, []] })
  expect(dirOf(second)).toBe(dirOf(first))
  expect(processOf(second).pid).not.toBe(pid)
  await rename(`${supervisorProgram}.away`, supervisorProgram)
  await vi.waitFor(() => expect(processOf(first).pid).toBe(processOf(second).pid), { timeout: 5_000, interval: 10 })
  expect(await call(first)).toMatchObject({ value: [true, 2, []] })
})

describe('nothing is shared', () => {
  test('where the app is unclear', async () => {
    const first = await create()
    process.argv[1] = ''
    const second = await create()
    const third = await create()
    expect(new Set([first, second, third].map((sandbox) => processOf(sandbox).pid)).size).toBe(3)
    for (const sandbox of [second, third]) {
      expect(basename(dirOf(sandbox))).toMatch(/^iso4-v8-/)
      await expectRuns(sandbox)
    }
  })

  /**
   * Says that the app's directory is this one, and starts nothing for it.
   * @param dir
   * @param app
   */
  async function names(dir: string, app: string): Promise<void> {
    const path = await program('names', [
      `[ "$1" = --shared-in ] || exec '${realProgram}' "$@"`,
      `printf '%s\\n' ${VERSION} running 'dir ${dir}' 'app ${app}'`,
    ].join('\n'))
    vi.mocked(binary.resolveSupervisorBinary).mockImplementation(() => path)
  }

  test.each([
    ['others have rights on', 0o755],
    ['is a link', undefined],
  ])('in a directory that %s, and nothing connects to it', async (_name, mode) => {
    const dir = join(root, 'd')
    await mkdir(dir, { mode: 0o700 })
    let connections = 0
    const server = createServer(() => connections++)
    await new Promise<void>((resolve) => {
      server.listen(join(dir, 'ctl.sock'), resolve)
    })
    if (mode === undefined)
      await symlink(dir, join(root, 'link'))
    else
      await chmod(dir, mode)
    await names(mode === undefined ? join(root, 'link') : dir, 'a')
    const sandbox = await create()
    expect(basename(dirOf(sandbox))).toMatch(/^iso4-v8-/)
    await expectRuns(sandbox)
    expect(connections).toBe(0)
    server.close()
  })

  test('in the directory of another app of this user', async () => {
    const dir = join(base, 'b')
    await mkdir(dir, { mode: 0o700 })
    expect(rawStart(realProgram, ['--dir', dir, '--app', 'b'])[1]).toBe('ready')
    await names(dir, 'a')
    const sandbox = await create()
    expect(basename(dirOf(sandbox))).toMatch(/^iso4-v8-/)
    await expectRuns(sandbox)
    const owner = await rawJoin(dir)
    expect(owner.answer.type).toBe('welcome')
    owner.socket.destroy()
  })
})

describe('members in two processes', () => {
  const src = (name: string): string => JSON.stringify(join(import.meta.dirname, '../src', name))
  const hooks = join(import.meta.dirname, 'ts-hooks.mjs')

  /**
   * A program with a script file. It says one line, then waits for a line.
   * @param code
   */
  async function host(code: string): Promise<{ proc: ChildProcess, said: string, go: () => void, closed: Promise<unknown> }> {
    const script = join(root, 'host.mjs')
    await writeFile(script, `
      const say = async (line) => {
        console.log(line)
        await new Promise((resolve) => process.stdin.once('data', resolve))
      }
      ${code}
    `)
    const proc = spawn(process.execPath, ['--import', hooks, script], { stdio: ['pipe', 'pipe', 'inherit'] })
    const closed = new Promise((resolve) => {
      proc.once('exit', resolve)
    })
    const said = await new Promise<string>((resolve, reject) => {
      proc.stdout.once('data', (data) => resolve(String(data).trimEnd()))
      proc.once('exit', () => reject(new Error('the host ended early')))
    })
    return { proc, said, go: () => proc.stdin.write('go\n'), closed }
  }

  /**
   * A program that takes whoever asks for a member of the app with this directory.
   * @param dir
   */
  function takesFor(dir: string): Promise<string> {
    return program('takes-for', [
      `[ "$1" = --shared-in ] || exec '${supervisorProgram}' "$@"`,
      `printf '%s\\n' ${VERSION} running 'dir ${dir}' 'app ${basename(dir)}'`,
    ].join('\n'))
  }

  test('the exit of one that has no supervisor leaves the directory to the others', async () => {
    const sandbox = await create()
    const dir = dirOf(sandbox)
    const { pid } = processOf(sandbox)
    const { closed, go } = await host(`
      const { Supervision } = await import(${src('supervisor.ts')})
      let failed
      const failure = new Promise((resolve) => { failed = resolve })
      const supervision = new Supervision({
        path: ${JSON.stringify(await takesFor(dir))}, binaryPath: '/x', warmBudgetBytes: 1, hostReserveBytes: 0,
      }, true, { onEvent: () => {}, onFailure: failed, onOtherSecret: () => {} })
      await supervision.start()
      await say(supervision.dir.path)
      await failure
      process.exit(0)
    `)
    const old = supervisor()
    await rename(supervisorProgram, `${supervisorProgram}.away`)
    process.kill(old, 'SIGKILL')
    go()
    expect(await closed).toBe(0)
    expect(existsSync(dir)).toBe(true)
    await rename(`${supervisorProgram}.away`, supervisorProgram)
    await anotherSupervisor(old)
    await expectRuns(sandbox)
    if (!TRACED)
      expect(processOf(sandbox).pid).toBe(pid)
  })

  test('the end of the main process ends it for all, and nobody tries again', async () => {
    const { proc, said, closed } = await host(`
      const { createSandbox } = await import(${src('index.ts')})
      const sandbox = await createSandbox()
      const { dir, pid } = sandbox.processes.process
      await say(JSON.stringify({ dir: dir.path, pid }))
    `)
    const { dir, pid } = JSON.parse(said) as { dir: string, pid: number }
    const path = await takesFor(dir)
    vi.mocked(binary.resolveSupervisorBinary).mockImplementation(() => path)
    const sandbox = await create()
    expect(processOf(sandbox).pid).toBe(pid)
    const run = await held(sandbox)
    proc.kill('SIGKILL')
    await closed
    expect(await run.result).toMatchObject({ ok: false, error: { code: 'ERR_CHILD_UNREACHABLE' } })
    await vi.waitFor(async () => {
      expect(await sandbox.run({ code: 'export default 1' })).toMatchObject({
        ok: false,
        error: { code: 'ERR_CHILD_UNREACHABLE', message: expect.stringContaining('main process of this app has ended') },
      })
    }, { timeout: 5_000, interval: 20 })
    const { supervision } = (sandbox as unknown as { processes: { supervision: { replacing: unknown } } }).processes
    expect(supervision.replacing).toBeUndefined()
    expect(supervisors()).toEqual([])
    await sandbox.dispose()
    expect(await readdir(base)).toEqual([])
  })
})

describe('a prefix that broke for another sandbox', () => {
  const BROKEN = { id: 'broken', code: 'throw new Error(String(Math.random())); export default () => 1' }
  const statsSocket = async (sandbox: Sandbox): Promise<Socket> => {
    const runtime = (sandbox as unknown as { processes: { process: { statsClient: Promise<{ socket: Socket }> } } }).processes.process
    return (await runtime.statsClient).socket
  }

  test('is not evaluated again when only the connection for stats() is lost', async () => {
    const both = [await create(), await create()] as const
    const [first, second] = [await both[0].prepare(BROKEN), await both[1].prepare(BROKEN)]
    const failed = await first.call({ export: 'default' }) as { error: Error }
    expect(failed).toMatchObject({ ok: false, error: { code: 'ERR_USER_CODE' } })
    const [run] = clientsOf(both[1])
    ;(await statsSocket(both[1])).destroy()
    // The number is that of the first evaluation.
    await expect(second.call({ export: 'default' })).rejects.toMatchObject({
      code: 'ERR_PREFIX_BROKEN',
      cause: { message: failed.error.message },
    })
    expect(run!.usable).toBe(true)
    // A user who prepares it again wants another try.
    const again = await (await both[1].prepare(BROKEN)).call({ export: 'default' }) as { error: Error }
    expect(again).toMatchObject({ ok: false, error: { code: 'ERR_USER_CODE' } })
    expect(again.error.message).not.toBe(failed.error.message)
  })

  test('is prepared again when all connections are lost', async () => {
    const both = [await create(), await create()] as const
    const [first, second] = [await both[0].prepare(BROKEN), await both[1].prepare(BROKEN)]
    const failed = await first.call({ export: 'default' }) as { error: Error }
    for (const socket of [await statsSocket(both[1]), ...clientsOf(both[1]).map((client) => client.socket)])
      socket.destroy()
    const again = await second.call({ export: 'default' }) as { error: Error }
    expect(again).toMatchObject({ ok: false, error: { code: 'ERR_USER_CODE' } })
    expect(again.error.message).not.toBe(failed.error.message)
  })
})

describe('a prefix that the process has forgotten', () => {
  async function forgetful(withConnection: boolean): Promise<unknown> {
    const sandbox = await create()
    const prefix = await sandbox.prepare(COUNTER)
    await prefix.call({ export: 'count' })
    const [{ client }] = connectionsOf(sandbox).connections as [{ client: { prefixRun: (...args: unknown[]) => Promise<unknown>, disposePrefix: (id: string) => Promise<unknown> } }]
    const { prefixRun } = client
    vi.spyOn(client, 'prefixRun').mockImplementationOnce(async (...args) => {
      // As if the process had closed all connections right before this one.
      await client.disposePrefix(COUNTER.id)
      if (withConnection) {
        const runtime = (sandbox as unknown as { processes: { process: { statsClient: Promise<{ socket: Socket }> } } }).processes.process
        ;(await runtime.statsClient).socket.destroy()
      }
      return prefixRun.apply(client, args)
    })
    return prefix.call({ export: 'count' })
  }

  test('with a connection is prepared again', async () => {
    expect(await forgetful(true)).toMatchObject({ value: 1 })
  })

  test('in any other way is not: somebody may have revoked it', async () => {
    expect(await forgetful(false)).toMatchObject({ ok: false, error: { code: 'ERR_PREFIX_UNKNOWN' } })
  })
})
