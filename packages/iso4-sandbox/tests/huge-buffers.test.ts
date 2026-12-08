import type { CallResult, MemoryLimit, RunResult, Sandbox } from '../src/index.js'
import { afterAll, beforeAll, describe, expect, test } from 'vitest'
import { createSandbox } from '../src/index.js'

// A single buffer above the hard line (or 32 GiB minus 1 uncapped) is a
// RangeError in the guest; it used to abort the child with every run in it.

const ABOVE_ANY_CAP = [
  'new ArrayBuffer(2 ** 40)',
  'new Float64Array(10e9)',
  'new ArrayBuffer(8, { maxByteLength: 2 ** 36 })',
  'new ArrayBuffer(8).transfer(2 ** 40)',
]
const ABOVE_128 = [
  'new ArrayBuffer(400 * 1024 * 1024)',
  'new Uint8Array(400 * 1024 * 1024)',
  'new ArrayBuffer(8, { maxByteLength: 400 * 1024 * 1024 })',
]

const WITHIN_CAP = `
  const r = new ArrayBuffer(8, { maxByteLength: 64 * 1024 * 1024 })
  r.resize(32 * 1024 * 1024)
  let over
  try { r.resize(64 * 1024 * 1024 + 1) } catch (e) { over = e.constructor.name }
  export default [r.byteLength, over, new ArrayBuffer(8).transfer(1024 * 1024).byteLength].join()`
const UNCAPPED_300 = 'export default new Uint8Array(300 * 1024 * 1024).length'
const FIXED_CROSSING = `
  const keep = []
  while (true) keep.push(new Uint8Array(16 * 1024 * 1024))`

let sandbox: Sandbox
beforeAll(async () => {
  sandbox = await createSandbox({ maxConcurrentRuns: 4 })
})
afterAll(async () => {
  await sandbox.dispose()
})

type Execute = (code: string) => Promise<RunResult | CallResult>
interface Warm { execute: Execute, [Symbol.asyncDispose]: () => Promise<void> }

function caught(expr: string): string {
  return `let r; try { ${expr}; r = 'ok' } catch (e) { r = e.constructor.name } export default r`
}

function value(result: RunResult | CallResult): unknown {
  if (!result.ok)
    throw new Error(`run failed: ${JSON.stringify(result.error)}`)
  return 'value' in result ? result.value : result.exports.default
}

// No prefix.execute() here: each code becomes an exported function of one warm prefix.
async function warm(
  codes: string[],
  memoryMb: number | MemoryLimit,
  globals?: Record<string, () => Promise<unknown>>,
): Promise<Warm> {
  const code = codes
    .map((c, i) => `export async function c${i}() {\n${c.replace('export default ', 'return ')}\n}`)
    .join('\n')
  const prefix = await sandbox.prepare({ id: crypto.randomUUID(), code, memoryMb, ...(globals ? { globals } : {}) })
  return {
    execute: async (c) => {
      const i = codes.indexOf(c)
      if (i < 0)
        throw new Error(`code not in the prefix: ${c}`)
      return prefix.call({ export: `c${i}` })
    },
    [Symbol.asyncDispose]: async () => prefix.dispose(),
  }
}

for (const mode of ['one-off', 'warm'] as const) {
  for (const memoryMb of [128, 0]) {
    describe(`huge buffers: ${mode}, memoryMb ${memoryMb}`, () => {
      const cases = memoryMb === 128 ? [...ABOVE_ANY_CAP, ...ABOVE_128] : ABOVE_ANY_CAP
      let execute: Execute
      let prefix: Warm | undefined
      beforeAll(async () => {
        if (mode === 'one-off') {
          execute = (code) => sandbox.run({ code, limits: { memoryMb } })
        } else {
          prefix = await warm([
            ...cases.map(caught),
            'export default 1 + 1',
            `${cases[0]}; export default 1`,
            WITHIN_CAP,
            UNCAPPED_300,
            FIXED_CROSSING,
          ], memoryMb)
          execute = prefix.execute
        }
      })
      afterAll(async () => {
        await prefix?.[Symbol.asyncDispose]()
      })

      test('every case is a RangeError while a bystander runs, and the child lives', async () => {
        const bystander = sandbox.run({
          code: `await new Promise(r => setTimeout(r, 300)); export default 'by-ok'`,
        })
        for (const expr of cases)
          expect(value(await execute(caught(expr))), expr).toBe('RangeError')
        expect(value(await bystander)).toBe('by-ok')
        expect(value(await execute('export default 1 + 1'))).toBe(2)
      }, 15_000)

      test('uncaught, it surfaces as a user-code error', async () => {
        const result = await execute(`${cases[0]}; export default 1`)
        expect(result.ok).toBe(false)
        if (!result.ok) {
          expect(result.error.code).toBe('ERR_USER_CODE')
          expect(result.error.name).toBe('RangeError')
        }
        expect(value(await sandbox.run({ code: 'export default 1' }))).toBe(1)
      }, 15_000)

      test('buffers within the cap still work', async () => {
        expect(value(await execute(WITHIN_CAP))).toBe('33554432,RangeError,1048576')
      }, 15_000)

      if (memoryMb === 0) {
        test('an ordinary large buffer works uncapped', async () => {
          expect(value(await execute(UNCAPPED_300))).toBe(314572800)
        }, 15_000)
      } else {
        test('fixed buffers crossing the hard line are ERR_MEMORY_LIMIT', async () => {
          const result = await execute(FIXED_CROSSING)
          expect(result.ok).toBe(false)
          if (!result.ok)
            expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
          expect(value(await sandbox.run({ code: 'export default 1' }))).toBe(1)
        }, 15_000)
      }
    })
  }
}

test('host data refused by the allocator ends the run with ERR_MEMORY_LIMIT', async () => {
  const code = 'const keep = new Uint8Array(30 * 1024 * 1024); const x = await big(); export default x.length + keep.length'
  await using prefix = await warm([code], 32, { big: async () => new Uint8Array(28 * 1024 * 1024) })
  const result = await prefix.execute(code)
  expect(result.ok).toBe(false)
  if (!result.ok)
    expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
  expect(value(await sandbox.run({ code: 'export default 1' }))).toBe(1)
}, 15_000)

// Relies on typed arrays never living on the JS heap (`v8_typed_array_max_size_in_heap = 0`
// in vendor/v8/.gn): on-heap, `JSTypedArray::GetBuffer` is fatal on a refused allocation.
for (const mode of ['one-off', 'warm'] as const) {
  describe(`budget nearly full: ${mode}`, () => {
    // memoryMb 32: the hard line is 32 MB one-off and 48 MB on a prefix.
    const hardMb = mode === 'one-off' ? 32 : 48
    const big = `const big = new Uint8Array(${hardMb} * 1024 * 1024 - 768 * 1024)`
    let execute: Execute
    beforeAll(async () => {
      if (mode === 'one-off') {
        execute = (code) => sandbox.run({ code, limits: { memoryMb: 32 } })
      } else {
        execute = async (code) => {
          await using prefix = await warm([code], 32)
          return await prefix.execute(code)
        }
      }
    })

    test('small arrays, then .buffer of each: ERR_MEMORY_LIMIT or success, never a dead child', async () => {
      const bystander = sandbox.run({
        code: `await new Promise(r => setTimeout(r, 300)); export default 'by-ok'`,
      })
      const cases = [
        `${big}; const small = []
         for (let i = 0; i < 40000; i++) small.push(new Uint8Array(64))
         let n = 0; for (const a of small) n += a.buffer.byteLength
         export default n`,
        `${big}; export default new Uint8Array([1, 2, 3])`,
      ]
      for (const code of cases) {
        const result = await execute(code)
        if (!result.ok)
          expect(result.error.code, code).toBe('ERR_MEMORY_LIMIT')
      }
      expect(value(await bystander)).toBe('by-ok')
      expect(value(await execute('export default 1 + 1'))).toBe(2)
    }, 15_000)
  })
}
