import type { CallResult, MemoryLimit, RunResult, Sandbox } from '../src/index.js'
import { afterAll, beforeAll, describe, expect, test } from 'vitest'
import { createSandbox } from '../src/index.js'

// resize() commits memory outside the ArrayBuffer allocator; the runtime
// polls V8's external total against the hard line while a run executes.

// Bounded at 1 GB so a missing check fails the test instead of eating memory.
const GROW_RESIZED = `
  const keep = []
  for (let i = 0; i < 64; i++) {
    const b = new ArrayBuffer(0, { maxByteLength: 16 * 1024 * 1024 })
    b.resize(16 * 1024 * 1024)
    new Uint8Array(b).fill(1)
    keep.push(b)
  }
  export default 'not ended'`
const GROW_RESIZED_16 = GROW_RESIZED.replace('i < 64', 'i < 16')

const ONE_RESIZED = `
  const b = new ArrayBuffer(0, { maxByteLength: 48 * 1024 * 1024 })
  b.resize(48 * 1024 * 1024)
  const v = new Uint8Array(b)
  v.fill(7)
  export default v[v.length - 1] + b.byteLength`

const DROP_16 = `
  const b = new ArrayBuffer(0, { maxByteLength: 16 * 1024 * 1024 })
  b.resize(16 * 1024 * 1024)
  new Uint8Array(b)[0] = 1
  export default 1`

const KEEP_7 = `
  globalThis.keep = [0, 1, 2, 3, 4, 5, 6].map(() => {
    const b = new ArrayBuffer(0, { maxByteLength: 24 * 1024 * 1024 })
    b.resize(24 * 1024 * 1024)
    return b
  })
  export default 1`

let sandbox: Sandbox
beforeAll(async () => {
  sandbox = await createSandbox({ maxConcurrentRuns: 4 })
})
afterAll(async () => {
  await sandbox.dispose()
})

type Execute = (code: string) => Promise<RunResult | CallResult>

function value(result: RunResult | CallResult): unknown {
  if (!result.ok)
    throw new Error(`run failed: ${JSON.stringify(result.error)}`)
  return 'value' in result ? result.value : result.exports.default
}

// No prefix.execute() here: each code becomes an exported function of one warm prefix.
async function warm(
  codes: string[],
  memoryMb: number | MemoryLimit,
): Promise<{ execute: Execute, dispose: () => Promise<void> }> {
  const code = codes
    .map((c, i) => `export async function c${i}() {\n${c.replace('export default ', 'return ')}\n}`)
    .join('\n')
  const prefix = await sandbox.prepare({ id: crypto.randomUUID(), code, memoryMb })
  return {
    execute: async (c) => {
      const i = codes.indexOf(c)
      if (i < 0)
        throw new Error(`code not in the prefix: ${c}`)
      return prefix.call({ export: `c${i}` })
    },
    dispose: async () => prefix.dispose(),
  }
}

for (const mode of ['one-off', 'warm'] as const) {
  for (const memoryMb of [128, 0]) {
    describe(`resizable buffers: ${mode}, memoryMb ${memoryMb}`, () => {
      let execute: Execute
      let dispose: (() => Promise<void>) | undefined
      beforeAll(async () => {
        if (mode === 'one-off') {
          execute = (code) => sandbox.run({ code, limits: { memoryMb } })
        } else {
          const codes = [ONE_RESIZED, DROP_16, GROW_RESIZED, GROW_RESIZED_16, KEEP_7, 'export default 1 + 1']
          ;({ execute, dispose } = await warm(codes, memoryMb))
        }
      })
      afterAll(async () => {
        await dispose?.()
      })

      test('one resizable buffer within the line, resized and used, works', async () => {
        expect(value(await execute(ONE_RESIZED))).toBe(7 + 48 * 1024 * 1024)
      }, 15_000)

      if (mode === 'warm' && memoryMb !== 0) {
        test('many short runs that each drop a resized buffer stay bounded', async () => {
          // Each run ends well before the first 10 ms poll; the turn-end check collects.
          for (let i = 0; i < 40; i++) {
            const r = await execute(DROP_16)
            expect(value(r), `run ${i}`).toBe(1)
            expect(r.memoryBytes!, `run ${i}`).toBeLessThan(160 * 1024 * 1024)
          }
        }, 30_000)
      }

      if (memoryMb === 0) {
        test('no limit: resized memory never ends a run', async () => {
          expect(value(await execute(GROW_RESIZED_16))).toBe('not ended')
        }, 15_000)
      } else {
        test('resized memory over the hard line is ERR_MEMORY_LIMIT, and the child lives', async () => {
          const bystander = sandbox.run({
            code: `await new Promise(r => setTimeout(r, 300)); export default 'by-ok'`,
          })
          const result = await execute(GROW_RESIZED)
          expect(result.ok).toBe(false)
          if (!result.ok)
            expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
          expect(value(await bystander)).toBe('by-ok')
          expect(value(await execute('export default 1 + 1'))).toBe(2)
        }, 15_000)

        test('a short run ending with live resized memory over the line is ERR_MEMORY_LIMIT', async () => {
          const bystander = sandbox.run({
            code: `await new Promise(r => setTimeout(r, 300)); export default 'by-ok'`,
          })
          const result = await execute(KEEP_7)
          expect(result.ok).toBe(false)
          if (!result.ok)
            expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
          expect(value(await bystander)).toBe('by-ok')
          expect(value(await execute('export default 1 + 1'))).toBe(2)
        }, 15_000)
      }
    })
  }
}

test('one resized buffer at a time through a 64 MB line: dead ones are collected, the run lives', async () => {
  const result = await sandbox.run({
    code: `
      let n = 0
      for (let i = 0; i < 64; i++) {
        const b = new ArrayBuffer(0, { maxByteLength: 16 * 1024 * 1024 })
        b.resize(16 * 1024 * 1024)
        new Uint8Array(b).fill(1)
        n += b.byteLength
      }
      export default n`,
    limits: { memoryMb: 64 },
  })
  expect(value(result)).toBe(1024 * 1024 * 1024)
}, 15_000)

test('a warm instance whose runs each drop a 48 MB resized buffer keeps serving', async () => {
  await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  // The spin keeps each run executing across several 10 ms memory checks.
  await using prefix = await sandbox.prepare({
    id: crypto.randomUUID(),
    code: `export function run() {
      const b = new ArrayBuffer(0, { maxByteLength: 48 * 1024 * 1024 })
      b.resize(48 * 1024 * 1024)
      new Uint8Array(b).fill(1)
      let x = 0
      for (let i = 0; i < 3e7; i++) x += i
      return x > 0
    }`,
    memoryMb: 128,
  })
  for (let i = 0; i < 8; i++) {
    const r = await prefix.call({ export: 'run' })
    expect(value(r), `run ${i}`).toBe(true)
    expect(r.memoryBytes!, `run ${i}`).toBeLessThan(160 * 1024 * 1024)
  }
}, 60_000)

test('resized memory counts toward the soft line: the instance is retired', async () => {
  // Mirrors the heap soft-line test in capacity.test.ts, with resized buffers.
  await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  await using leaky = await sandbox.prepare({
    id: crypto.randomUUID(),
    code: `
      const keep = []
      let n = 0
      export function grow(mb) {
        const b = new ArrayBuffer(0, { maxByteLength: mb * 1024 * 1024 })
        b.resize(mb * 1024 * 1024)
        new Uint8Array(b).fill(1)
        keep.push(b)
        return ++n
      }`,
    memoryMb: { soft: 32, hard: 512 },
  })
  const seen: number[] = []
  for (let i = 0; i < 3; i++) {
    const r = await leaky.call({ export: 'grow', args: [40] })
    expect(r.ok).toBe(true)
    if (r.ok)
      seen.push(r.value as number)
  }
  expect(seen.slice(0, 2)).toEqual([1, 2])
  expect(seen[2]).toBe(1)
}, 15_000)

describe('a sync prefix.call ending over the hard line', () => {
  // hard-only: no soft line can retire the instance first.
  const PREFIX = `
    const keep = []
    const grow = () => {
      for (let i = 0; i < 3; i++) {
        const b = new ArrayBuffer(0, { maxByteLength: 24 * 1024 * 1024 })
        b.resize(24 * 1024 * 1024)
        keep.push(b)
      }
    }
    export function hold() { grow(); return 1 }
    export function viaGetter() { return { get x() { grow(); return 1 } } }
    export function ok() { return 2 }`

  for (const exportName of ['hold', 'viaGetter']) {
    test(`${exportName}: ERR_MEMORY_LIMIT for that call, child alive, next call works`, async () => {
      await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: PREFIX, memoryMb: { hard: 64 } })
      const result = await prefix.call({ export: exportName })
      expect(result.ok).toBe(false)
      if (!result.ok)
        expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
      const next = await prefix.call({ export: 'ok' })
      expect(next.ok && next.value).toBe(2)
      expect(value(await sandbox.run({ code: 'export default 1' }))).toBe(1)
    }, 15_000)
  }
})

test('garbage over the soft line does not retire a warm instance; live memory still does', async () => {
  await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  // 20 MB live raises the GC base, so one dropped 20 MB buffer stays under the
  // step yet puts the figure over the 32 MB soft line.
  await using dropping = await sandbox.prepare({
    id: crypto.randomUUID(),
    code: `
      const live = new Uint8Array(20 * 1024 * 1024).fill(1)
      let n = 0
      export function drop() { new Uint8Array(20 * 1024 * 1024).fill(1); return ++n * live[0] }`,
    memoryMb: 32,
  })
  for (let i = 1; i <= 8; i++) {
    const r = await dropping.call({ export: 'drop' })
    expect(r.ok && r.value, `call ${i}: same instance`).toBe(i)
    expect(r.memoryBytes!, `call ${i}`).toBeLessThan(32 * 1024 * 1024)
  }
  // Live 40 and 60 MB at two consecutive finishes: retired, as before.
  await using holding = await sandbox.prepare({
    id: crypto.randomUUID(),
    code: `
      const keep = []
      let n = 0
      export function hold() { keep.push(new Uint8Array(20 * 1024 * 1024).fill(1)); return ++n }`,
    memoryMb: { soft: 32, hard: 128 },
  })
  const seen: unknown[] = []
  for (let i = 0; i < 4; i++) {
    const r = await holding.call({ export: 'hold' })
    seen.push(r.ok && r.value)
  }
  expect(seen).toEqual([1, 2, 3, 1])
}, 30_000)

test('stream chunks kept past the hard line end the run with ERR_MEMORY_LIMIT', async () => {
  const chunk = 64 * 1024
  let sent = 0
  // 128 MB in 64 KiB chunks, kept by the guest, against a 32 MB line.
  const body = (): ReadableStream<Uint8Array> => new ReadableStream({
    pull(controller) {
      if (sent >= 128 * 1024 * 1024)
        return controller.close()
      sent += chunk
      controller.enqueue(new Uint8Array(chunk))
    },
  })
  const result = await sandbox.run({
    code: `
      const res = await give()
      const keep = []
      for await (const c of res.body) keep.push(c)
      export default keep.length`,
    globals: { give: async () => new Response(body()) },
    limits: { memoryMb: 32, maxBridgeCalls: 2, wallTimeMs: 20_000 },
  })
  expect(result.ok).toBe(false)
  if (!result.ok)
    expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
  expect(value(await sandbox.run({ code: 'export default 1' }))).toBe(1)
}, 30_000)

describe('memoryMb is one line for JS heap and buffers together', () => {
  // 0.6 of a 128 MB line on each side; each alone fits.
  const HEAP = 'globalThis.h = Array.from({ length: 77 * 16 }, () => new Array(8192).fill(0.5))\n'
  const FIXED = 'globalThis.f = new Uint8Array(77 * 1024 * 1024).fill(1)\n'
  const RESIZED = `globalThis.r = (() => {
    const b = new ArrayBuffer(0, { maxByteLength: 77 * 1024 * 1024 })
    b.resize(77 * 1024 * 1024)
    new Uint8Array(b).fill(1)
    return b
  })()\n`

  // A warm instance keeps its globals between runs: one prefix per test.
  const target = async (mode: 'one-off' | 'warm', codes: string[]) => {
    const prefix = mode === 'warm' ? await warm(codes, { hard: 128 }) : undefined
    return {
      execute: (code: string): Promise<RunResult | CallResult> => prefix
        ? prefix.execute(code)
        : sandbox.run({ code, limits: { memoryMb: 128 } }),
      [Symbol.asyncDispose]: async () => prefix?.dispose(),
    }
  }

  for (const mode of ['one-off', 'warm'] as const) {
    for (const [name, buffer] of [['fixed', FIXED], ['resized', RESIZED]] as const) {
      test(`${mode}: heap plus ${name} buffers over the line is ERR_MEMORY_LIMIT, and the child lives`, async () => {
        const both = `${HEAP}${buffer}export default 1`
        await using t = await target(mode, [both, 'export default 1 + 1'])
        const bystander = sandbox.run({
          code: `await new Promise(r => setTimeout(r, 300)); export default 'by-ok'`,
        })
        const result = await t.execute(both)
        expect(result.ok).toBe(false)
        if (!result.ok)
          expect(result.error.code).toBe('ERR_MEMORY_LIMIT')
        expect(value(await bystander)).toBe('by-ok')
        expect(value(await t.execute('export default 1 + 1'))).toBe(2)
      }, 15_000)
    }

    for (const [name, part] of [['heap', HEAP], ['fixed buffers', FIXED], ['resized buffers', RESIZED]] as const) {
      test(`${mode}: ${name} alone fits`, async () => {
        const alone = `${part}export default 1`
        await using t = await target(mode, [alone])
        expect(value(await t.execute(alone))).toBe(1)
      }, 15_000)
    }
  }
})

test('a warm worker holding 20 MB and dropping 12 MB per call at memoryMb 32 is collected at the soft line, not retired', async () => {
  // The live 20 MB raises the dead-buffer guard's base, so the dropped 12 MB
  // stay under its 24 MB step; without the run-end collection the second call
  // already reports over 32 MB.
  await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  await using prefix = await sandbox.prepare({
    id: crypto.randomUUID(),
    code: `
      const live = new Uint8Array(20 * 1024 * 1024).fill(1)
      let n = 0
      export function drop() { new Uint8Array(12 * 1024 * 1024).fill(1); return ++n * live[0] }`,
    memoryMb: 32,
  })
  for (let i = 1; i <= 12; i++) {
    const r = await prefix.call({ export: 'drop' })
    expect(r.ok && r.value, `call ${i}: same worker`).toBe(i)
    expect(r.memoryBytes!, `call ${i}`).toBeLessThanOrEqual(32 * 1024 * 1024)
  }
}, 30_000)
