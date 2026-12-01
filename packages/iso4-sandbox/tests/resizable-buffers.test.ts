import type { RunResult, Sandbox } from '../src/types'
import { afterAll, beforeAll, describe, expect, test } from 'vitest'
import { createSandbox } from '../src/index'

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

const ONE_RESIZED = `
  const b = new ArrayBuffer(0, { maxByteLength: 48 * 1024 * 1024 })
  b.resize(48 * 1024 * 1024)
  const v = new Uint8Array(b)
  v.fill(7)
  export default v[v.length - 1] + b.byteLength`

function value(result: RunResult): unknown {
  if (!result.ok)
    throw new Error(`run failed: ${JSON.stringify(result.error)}`)
  return result.exports.default
}

let sandbox: Sandbox
beforeAll(async () => {
  sandbox = await createSandbox({ maxConcurrentRuns: 4 })
})
afterAll(async () => {
  await sandbox.dispose()
})

for (const mode of ['one-off', 'warm'] as const) {
  for (const memoryMb of [128, 0]) {
    describe(`resizable buffers: ${mode}, memoryMb ${memoryMb}`, () => {
      let execute: (code: string) => Promise<RunResult>
      beforeAll(async () => {
        if (mode === 'one-off') {
          execute = (code) => sandbox.run({ code, limits: { memoryMb } })
        } else {
          const prefix = await sandbox.prepare({ code: 'export const b = 1', memoryMb })
          execute = (code) => prefix.execute({ code })
        }
      })

      test('one resizable buffer within the line, resized and used, works', async () => {
        expect(value(await execute(ONE_RESIZED))).toBe(7 + 48 * 1024 * 1024)
      }, 15_000)

      if (mode === 'warm') {
        test('many short runs that each drop a resized buffer stay bounded', async () => {
          // Each run ends well before the first 10 ms poll; the turn-end check collects.
          const code = `
            const b = new ArrayBuffer(0, { maxByteLength: 16 * 1024 * 1024 })
            b.resize(16 * 1024 * 1024)
            new Uint8Array(b)[0] = 1
            export default 1`
          for (let i = 0; i < 40; i++) {
            const r = await execute(code)
            expect(value(r), `run ${i}`).toBe(1)
            expect(r.heapUsedBytes!, `run ${i}`).toBeLessThan(160 * 1024 * 1024)
          }
        }, 30_000)
      }

      if (memoryMb === 0) {
        test('no limit: resized memory never ends a run', async () => {
          const code = GROW_RESIZED.replace('i < 64', 'i < 16')
          expect(value(await execute(code))).toBe('not ended')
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
          const result = await execute(`
            globalThis.keep = [0, 1, 2, 3, 4, 5, 6].map(() => {
              const b = new ArrayBuffer(0, { maxByteLength: 24 * 1024 * 1024 })
              b.resize(24 * 1024 * 1024)
              return b
            })
            export default 1`)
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
  await using prefix = await sandbox.prepare({ code: 'export const b = 1', memoryMb: 128 })
  // The spin keeps each run executing across several 10 ms memory checks.
  const code = `
    const b = new ArrayBuffer(0, { maxByteLength: 48 * 1024 * 1024 })
    b.resize(48 * 1024 * 1024)
    new Uint8Array(b).fill(1)
    let x = 0
    for (let i = 0; i < 3e7; i++) x += i
    export default x > 0`
  for (let i = 0; i < 8; i++) {
    const r = await prefix.execute({ code })
    expect(value(r), `run ${i}`).toBe(true)
    expect(r.heapUsedBytes!, `run ${i}`).toBeLessThan(160 * 1024 * 1024)
  }
}, 60_000)

test('resized memory counts toward the soft line: the instance is retired', async () => {
  // Mirrors the heap soft-line test in capacity.test.ts, with resized buffers.
  await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  await using leaky = await sandbox.prepare({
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
      await using prefix = await sandbox.prepare({ code: PREFIX, memoryMb: { hard: 64 } })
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
    code: `
      const live = new Uint8Array(20 * 1024 * 1024).fill(1)
      let n = 0
      export function drop() { new Uint8Array(20 * 1024 * 1024).fill(1); return ++n * live[0] }`,
    memoryMb: 32,
  })
  for (let i = 1; i <= 8; i++) {
    const r = await dropping.call({ export: 'drop' })
    expect(r.ok && r.value, `call ${i}: same instance`).toBe(i)
    expect(r.heapUsedBytes!, `call ${i}`).toBeLessThan(32 * 1024 * 1024)
  }
  // Live 40 and 60 MB at two consecutive finishes: retired, as before.
  await using holding = await sandbox.prepare({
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

test('the run-end collection leaves no stop request for the next call', async () => {
  await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  await using prefix = await sandbox.prepare({ code: 'export const b = 1', memoryMb: { soft: 1, hard: 16 } })
  const heavy = `
    let s = ''
    for (let i = 0; i < 12 * 16; i++) s += String.fromCharCode(97 + (i % 26)).repeat(65536)
    globalThis.keep = s
    keep.charCodeAt(5)
    const b = new ArrayBuffer(0, { maxByteLength: 6 * 1024 * 1024 })
    b.resize(6 * 1024 * 1024)
    new Uint8Array(b).fill(1)
    export default 'ok'`
  for (let i = 0; i < 3; i++) {
    const first = await prefix.execute({ code: heavy })
    expect(first.ok ? first.exports.default : first.error, `round ${i}: not relabelled`).toBe('ok')
    const next = await prefix.execute({ code: 'export default 1 + 1' })
    expect(next.ok ? next.exports.default : next.error, `round ${i}, after ${first.ok ? 'ok' : first.error.code}`).toBe(2)
  }
}, 30_000)
