import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { availableParallelism, tmpdir, totalmem } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'
import { stripVTControlCharacters } from 'node:util'
import { snapshotPackage } from 'tsnapi'
import { afterAll, beforeAll, describe, expect, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { createSandbox } from '../src/index.js'
import type { Sandbox, SandboxOptions } from '../src/index.js'

// The rows of a `visible-values.txt`: kind, name, value and what 0 means.
function rows(path: string): string[][] {
  return readFileSync(new URL(path, import.meta.url), 'utf8')
    .split('\n')
    .filter((line) => line && !line.startsWith('#'))
    .map((line) => line.split(' | '))
}

const OWN = rows('../src/visible-values.txt')
const RUNTIME = rows('../../../crates/types/src/visible-values.txt')
const MB = 1024 * 1024

let sandbox: Sandbox

beforeAll(async () => {
  sandbox = await createSandbox()
}, 20_000)

afterAll(async () => {
  await sandbox?.dispose()
})

async function evaluate(code: string, options: Omit<Parameters<Sandbox['run']>[0], 'code' | 'call'> = {}): Promise<any> {
  const result = await sandbox.run({ code, ...options })
  if (!result.ok)
    throw new Error(result.error.code)
  return result.exports.default
}

function prefix(options: Partial<Parameters<Sandbox['prepare']>[0]> = {}): ReturnType<Sandbox['prepare']> {
  return sandbox.prepare({ id: crypto.randomUUID(), code: 'export default () => {}', ...options })
}

function creates(options: SandboxOptions) {
  return async (): Promise<void> => {
    await using _sandbox = await createSandbox(options)
  }
}

async function socketDirectory(environment: Record<string, string | undefined>): Promise<void> {
  for (const [name, value] of Object.entries(environment))
    vi.stubEnv(name, value)
  try {
    await expect(createSandbox()).rejects.toThrow('/no/such/directory/iso4-v8-')
  } finally {
    vi.unstubAllEnvs()
  }
}

const CALLS = (count: number): string => `for (let i = 0; i < ${count}; i++) await a(); export default 1`

// One check per row whose value is text, by name and value.
const VALUES: Record<string, () => Promise<void>> = {
  'MemoryLimit.hard | required, in MB': () => expect(prefix({ memoryMb: {} as never })).rejects.toThrow(/hard must be/),
  'MemoryLimit.soft | none, in MB': async () => {
    await using own = await prefix({ memoryMb: { hard: 32 }, code: 'let n = 0; globalThis.b = new Uint8Array(24 << 20).fill(1); export default () => ++n' })
    for (const n of [1, 2, 3, 4]) {
      const result = await own.call({ export: 'default' })
      expect(result.ok && result.value).toBe(n)
    }
  },
  'TMPDIR | directory of the socket': () => socketDirectory({ TMPDIR: '/no/such/directory', TMP: '/other', TEMP: '/other' }),
  'TMP | directory of the socket without TMPDIR': () => socketDirectory({ TMPDIR: undefined, TMP: '/no/such/directory', TEMP: '/other' }),
  'TEMP | directory of the socket without TMPDIR and TMP': () => socketDirectory({ TMPDIR: undefined, TMP: undefined, TEMP: '/no/such/directory' }),
  'OneOffResourceLimits.memoryMb | that of the sandbox, in MB': async () => {
    await using small = await createSandbox({ memoryMb: 16 })
    const result = await small.run({ code: 'globalThis.b = new Uint8Array(24 << 20).fill(1); export default 1' })
    expect(result.ok).toBe(false)
  },
  'PrecompileOptions.memoryMb | that of the sandbox, in MB': async () => {
    await using small = await createSandbox({ memoryMb: { hard: 16 } })
    await using own = await small.prepare({ id: 'p', code: 'export default () => { globalThis.b = new Uint8Array(24 << 20).fill(1) }' })
    expect((await own.call({ export: 'default' })).ok).toBe(false)
  },
  'SandboxOptions.maxConcurrentRuns | starts at one per core, then follows the load': async () => {
    await using fresh = await createSandbox()
    expect((await fresh.stats()).slotLimit).toBe(availableParallelism())
  },
  'SandboxOptions.memoryBudgetMb | 80 % of the container limit after hostReserveMb, at least 64 MB': async () => {
    const limit = Math.min(process.constrainedMemory() || Infinity, totalmem()) / MB
    expect((await sandbox.stats()).budgetBytes).toBe(Math.max(64, Math.floor((limit - 128) * 0.8)) * MB)
  },
  'SandboxOptions.memoryBudgetMb, largest that counts | 9007199254740991 bytes': async () => {
    await using large = await createSandbox({ memoryBudgetMb: 1e15 })
    expect((await large.stats()).budgetBytes).toBe(9007199254740991)
  },
  'CallTarget.args | no arguments': async () => {
    const result = await sandbox.run({ code: 'export default (...args) => args.length', call: { export: 'default' } })
    expect(result.ok && result.value).toBe(0)
  },
  'GlobalOptions.enumerable | true': async () => {
    expect(await evaluate('export default Object.keys(globalThis).includes("a")', { globals: { a: { kind: 'data', value: 1 } } })).toBe(true)
  },
  'PrecompileOptions.globals | none': async () => {
    await using own = await prefix({ code: 'export default () => Object.keys(globalThis).length' })
    const result = await own.call({ export: 'default' })
    expect(result.ok && result.value).toBe(0)
  },
  'PrecompileOptions.imports | none': async () => {
    await using own = await prefix({ code: 'import "x"; export default () => 1' })
    const result = await own.call({ export: 'default' })
    expect(!result.ok && result.error.code).toBe('ERR_MODULE_NOT_FOUND')
  },
  'PrecompileOptions.limits | the defaults of ResourceLimits': async () => {
    await using own = await prefix({ code: 'export default async (n) => { for (let i = 0; i < n; i++) await a() }', globals: { a: () => 1 } })
    expect((await own.call({ export: 'default', args: [10] })).ok).toBe(true)
    const result = await own.call({ export: 'default', args: [11] })
    expect(!result.ok && result.error.code).toBe('ERR_BRIDGE_CALL_LIMIT_EXCEEDED')
  },
  'PrefixCallOptions.signal | none': async () => {
    await using own = await prefix()
    expect((await own.call({ export: 'default' })).ok).toBe(true)
  },
  'PrefixCallOptions.hardAbortSignal | none': async () => {
    await using own = await prefix()
    expect((await own.call({ export: 'default' })).ok).toBe(true)
  },
  'ReadExportsOptions.limits | the defaults of ResourceLimits': async () => {
    await expect(sandbox.readExports({ code: `export default new Uint8Array(${16 * MB})` })).rejects.toMatchObject({ code: 'ERR_EXPORT_TOO_LARGE' })
  },
  'RunOptions.globals | none': async () => {
    expect(await evaluate('export default Object.keys(globalThis).length')).toBe(0)
  },
  'RunOptions.imports | none': async () => {
    await expect(evaluate('import "x"; export default 1')).rejects.toThrow('ERR_MODULE_NOT_FOUND')
  },
  'RunOptions.limits | the defaults of ResourceLimits': async () => {
    expect((await sandbox.run({ code: CALLS(10), globals: { a: () => 1 } })).ok).toBe(true)
    await expect(evaluate(CALLS(11), { globals: { a: () => 1 } })).rejects.toThrow('ERR_BRIDGE_CALL_LIMIT_EXCEEDED')
  },
  'RunOptions.signal | none': async () => {
    expect(await evaluate('export default 1')).toBe(1)
  },
  'RunOptions.hardAbortSignal | none': async () => {
    expect(await evaluate('export default 1')).toBe(1)
  },
  'PrecompileOptions.filename | <prefix>': async () => {
    await using own = await prefix({ code: 'export default () => new Error("x").stack' })
    const result = await own.call({ export: 'default' })
    expect(result.ok && result.value).toContain('<prefix>:1:')
  },
  'PrefixCallOptions.globals | those of prepare()': async () => {
    await using own = await prefix({ code: 'export default () => a()', globals: { a: () => 7 } })
    const result = await own.call({ export: 'default' })
    expect(result.ok && result.value).toBe(7)
  },
  'PrefixCallOptions.imports | those of prepare()': async () => {
    await using own = await prefix({ code: 'import { a } from "x"; export default () => a()', imports: { x: { a: () => 7 } } })
    const result = await own.call({ export: 'default' })
    expect(result.ok && result.value).toBe(7)
  },
  'PrefixCallOptions.limits | those of prepare()': async () => {
    await using own = await prefix({ code: 'export default () => a()', globals: { a: () => 7 }, limits: { maxBridgeCalls: 1 } })
    expect((await own.call({ export: 'default' })).ok).toBe(true)
    await using two = await prefix({ code: 'export default async () => { await a(); await a() }', globals: { a: () => 7 }, limits: { maxBridgeCalls: 1 } })
    const result = await two.call({ export: 'default' })
    expect(!result.ok && result.error.code).toBe('ERR_BRIDGE_CALL_LIMIT_EXCEEDED')
  },
  'ReadExportsOptions.filename | <iso4>': async () => {
    expect((await sandbox.readExports({ code: 'export default new Error("x").stack' })).exports.default).toContain('<iso4>:1:')
  },
  'RunOptions.filename | <iso4>': async () => {
    expect(await evaluate('export default new Error("x").stack')).toContain('<iso4>:1:')
  },
  'SandboxOptions.binaryPath | the program of the platform package': async () => {
    expect(resolveRuntimeBinary()).toMatch(/iso4-v8-[a-z0-9-]+\/bin\/iso4-v8$/)
  },
  'iso4:runtime | waitUntil': async () => {
    expect(await evaluate('import * as m from "iso4:runtime"; export default Object.keys(m).join(", ")')).toBe('waitUntil')
  },
  'node:async_hooks | AsyncLocalStorage': async () => {
    expect(await evaluate('import * as m from "node:async_hooks"; export default Object.keys(m).join(", ")')).toBe('AsyncLocalStorage')
  },
  // Only what the release runner builds counts: a newer system links newer symbols.
  'linux | glibc 2.34 or newer': async () => {
    if (process.platform !== 'linux' || !process.env['CI'])
      return
    // The syscall check in CI puts a script in the program's place and keeps it as `.real`.
    const path = resolveRuntimeBinary()
    const program = readFileSync(existsSync(`${path}.real`) ? `${path}.real` : path, 'latin1')
    const needed = [...program.matchAll(/GLIBC_2\.(\d+)/g)].map(([, minor]) => Number(minor))
    expect(Math.max(...needed)).toBe(34)
  },
  'linux | kernel 5.13 or newer with Landlock': async () => {
    expect(readFileSync(new URL('../../../crates/server/src/hardening.rs', import.meta.url), 'utf8')).toContain('it needs Linux 5.13+ with landlock')
  },
}

// One check per row that says what 0 means, by name and meaning.
const refused = (field: string) => () => expect(sandbox.run({ code: 'export default 1', limits: { [field]: 0 } })).rejects.toThrow(TypeError)
const ZEROS: Record<string, () => Promise<void>> = {
  'MemoryLimit.hard | not allowed': () => expect(prefix({ memoryMb: { hard: 0 } })).rejects.toThrow(TypeError),
  'MemoryLimit.soft | not allowed': () => expect(prefix({ memoryMb: { soft: 0, hard: 8 } })).rejects.toThrow(TypeError),
  'OneOffResourceLimits.memoryMb | no limit': async () => {
    await using small = await createSandbox({ memoryMb: 16 })
    expect((await small.run({ code: 'globalThis.b = new Uint8Array(24 << 20).fill(1); export default 1', limits: { memoryMb: 0 } })).ok).toBe(true)
  },
  'PrecompileOptions.memoryMb | no limit': async () => {
    await using small = await createSandbox({ memoryMb: { hard: 16 } })
    await using own = await small.prepare({ id: 'p', memoryMb: 0, code: 'export default () => { globalThis.b = new Uint8Array(24 << 20).fill(1) }' })
    expect((await own.call({ export: 'default' })).ok).toBe(true)
  },
  'SandboxOptions.memoryMb | no limit': async () => {
    await using open = await createSandbox({ memoryMb: 0 })
    expect((await open.run({ code: 'globalThis.b = new Uint8Array(170 << 20).fill(1); export default 1' })).ok).toBe(true)
  },
  'SandboxOptions.hostReserveMb | no reserve': async () => {
    await using open = await createSandbox({ hostReserveMb: 0 })
    const limit = Math.min(process.constrainedMemory() || Infinity, totalmem()) / MB
    expect((await open.stats()).budgetBytes).toBe(Math.max(64, Math.floor(limit * 0.8)) * MB)
  },
  'SandboxOptions.maxConcurrentRuns | not allowed': () => expect(creates({ maxConcurrentRuns: 0 })()).rejects.toThrow(TypeError),
  'SandboxOptions.memoryBudgetMb | not allowed': () => expect(creates({ memoryBudgetMb: 0 })()).rejects.toThrow(TypeError),
  'SandboxOptions.maxQueuedRuns | no queue': async () => {
    await using single = await createSandbox({ maxConcurrentRuns: 1, maxQueuedRuns: 0 })
    const { promise, resolve } = Promise.withResolvers<void>()
    const first = single.run({ code: 'export default await a()', globals: { a: () => promise } })
    const second = await single.run({ code: 'export default 1' })
    resolve()
    expect(!second.ok && second.error.code).toBe('ERR_QUEUE_FULL')
    expect((await first).ok).toBe(true)
  },
  'ResourceLimits.cpuTimeMs | not allowed': refused('cpuTimeMs'),
  'ResourceLimits.wallTimeMs | not allowed': refused('wallTimeMs'),
  'ResourceLimits.graceMs | work left after the result ends at once': async () => {
    const result = await sandbox.run({ code: 'waitUntil(new Promise(() => {})); export default 1', limits: { graceMs: 0 } })
    expect(result.ok && result.waitUntil === undefined).toBe(true)
  },
  'ResourceLimits.maxBridgeCallBytes | no limit': async () => {
    expect(await evaluate(`export default await a(new Uint8Array(${16 * MB}))`, { globals: { a: (b: unknown) => (b as Uint8Array).length }, limits: { maxBridgeCallBytes: 0 } })).toBe(16 * MB)
  },
  'ResourceLimits.maxBridgeCalls | no limit': async () => {
    expect(await evaluate('let n = 0; for (let i = 0; i < 11; i++) n += await a(); export default n', { globals: { a: () => 1 }, limits: { maxBridgeCalls: 0 } })).toBe(11)
  },
  'ResourceLimits.maxExportBytes | no limit': async () => {
    expect((await evaluate(`export default new Uint8Array(${16 * MB})`, { limits: { maxExportBytes: 0 } })).length).toBe(16 * MB)
  },
  'ResourceLimits.maxStderrBytes | no limit': async () => {
    const result = await sandbox.run({ code: `for (let i = 0; i < 20; i++) console.error('x'.repeat(60000)); export default 1`, limits: { maxStderrBytes: 0 } })
    expect(result.stderr.join('').length).toBeGreaterThan(MB)
  },
  'ResourceLimits.maxStdoutBytes | no limit': async () => {
    const result = await sandbox.run({ code: `for (let i = 0; i < 20; i++) console.log('x'.repeat(60000)); export default 1`, limits: { maxStdoutBytes: 0 } })
    expect(result.stdout.join('').length).toBeGreaterThan(MB)
  },
}

describe('visible-values.txt', () => {
  const texts = OWN.filter(([, , value]) => !value!.startsWith('=')).map(([, name, value]) => `${name} | ${value}`)
  const zeros = [...OWN, ...RUNTIME].flatMap(([, name, , zero]) => zero ? [`${name} | ${zero.replace('0: ', '')}`] : [])

  test('every row with a text or a meaning of 0 has a check', () => {
    expect(texts.sort()).toEqual(Object.keys(VALUES).sort())
    expect(zeros.sort()).toEqual(Object.keys(ZEROS).sort())
  })

  test.each(Object.entries(VALUES))('%s', (_, check) => check())
  test.each(Object.entries(ZEROS))('0: %s', (_, check) => check())
})

test('the listed systems are those with a program', () => {
  const { optionalDependencies } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8')) as { optionalDependencies: Record<string, string> }
  const own = { platform: process.platform, arch: process.arch }
  const supported: string[] = []
  try {
    for (const platform of ['aix', 'darwin', 'freebsd', 'linux', 'win32']) {
      for (const arch of ['arm', 'arm64', 'ia32', 'loong64', 'ppc64', 'riscv64', 's390x', 'x64']) {
        Object.defineProperties(process, { platform: { value: platform }, arch: { value: arch } })
        try {
          resolveRuntimeBinary()
          supported.push(`@iso4/v8-${platform}-${arch}`)
        } catch (error) {
          if (!(error as Error).message.startsWith('Unsupported platform'))
            supported.push(`@iso4/v8-${platform}-${arch}`)
        }
      }
    }
  } finally {
    Object.defineProperties(process, { platform: { value: own.platform }, arch: { value: own.arch } })
  }
  expect(supported.sort()).toEqual(Object.keys(optionalDependencies).map((name) => name.replace('-gnu', '')).sort())
})

// These have no build, so nothing else compares them. `UPDATE_SNAPSHOT=1` writes them.
test.each(['darwin-arm64', 'linux-arm64-gnu', 'linux-x64-gnu'])('type snapshot of @iso4/v8-%s', async (platform) => {
  const result = await snapshotPackage(fileURLToPath(new URL(`../../iso4-v8-${platform}`, import.meta.url)), { entryFilter: ({ entryName }) => entryName === '.' })
  expect(result.diff).toBeNull()
})

test('a removed export is a line of the type snapshot', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'iso4-visible-'))
  try {
    writeFileSync(join(dir, 'package.json'), '{ "name": "x", "exports": { ".": "./index.js" } }')
    writeFileSync(join(dir, 'index.js'), 'export function kept() {}\nexport function removed() {}\n')
    await snapshotPackage(dir)
    writeFileSync(join(dir, 'index.js'), 'export function kept() {}\n')
    const { diff } = await snapshotPackage(dir)
    expect(stripVTControlCharacters(diff!)).toMatch(/^\s*-.*export function removed\(\) \{\}$/m)
  } finally {
    rmSync(dir, { recursive: true })
  }
})
