/**
 * Capacity manager acceptance tests.
 *
 * Two independent resources, two knobs: `maxConcurrentRuns` caps runs
 * executing at once (admission only — connections open on demand and are
 * reused), `memoryBudgetMb` is the ONE memory
 * mark — the runtime watches its own process RSS against it; at/above the
 * mark it evicts idle instances by `memoryBytes × idleTime` score AND stops
 * pooling new ones (prefix runs degrade to cold one-off isolates) until
 * RSS falls back to 80 % of the mark. There is no instance-count cap.
 * Saturation always queues FIFO (no policy knobs — the wait is bounded by
 * the running calls' own limits), and `stats()` reports the registry over
 * a dedicated control connection that never queues behind runs.
 */

import { readFileSync } from 'node:fs'
import { syncBuiltinESMExports } from 'node:module'
import os, { totalmem } from 'node:os'
import process from 'node:process'
import { describe, expect, test, vi } from 'vitest'
import { createSandbox } from '../src/index.js'

const COUNTER = 'let n = 0\nexport function bump() { return ++n }'

async function sleep(ms: number): Promise<void> {
  await new Promise((resolve) => {
    setTimeout(resolve, ms)
  })
}

/**
 * Holds its instance busy for `ms` so concurrent calls must overlap. The
 * hold parks on a host bridge sleep — the sandbox clock is frozen during
 * execution, so an in-sandbox spin-wait would never terminate — and a call
 * awaiting a bridge response holds its slot exactly like a running one.
 * Prefixes prepared from this must declare `globals: { hostSleep }`.
 */
const SLOW = `export async function slow(ms) {
  await hostSleep(ms)
  return 1
}`

const hostSleep = (ms: number): Promise<void> => sleep(ms)

describe('memory budget → live-isolate cap', () => {
  test('idle instances outlive the run-slot count under the default budget', async () => {
    // One run slot, but the budget-derived live cap (machine memory minus
    // the safety net) keeps BOTH prefixes resident: warming B evicts nothing.
    await using single = await createSandbox({ maxConcurrentRuns: 1 })
    await using prefixA = await single.prepare({ id: crypto.randomUUID(), code: COUNTER })
    await using prefixB = await single.prepare({ id: crypto.randomUUID(), code: COUNTER })

    const a1 = await prefixA.call({ export: 'bump' })
    expect(a1.ok && a1.value === 1).toBe(true)
    const b1 = await prefixB.call({ export: 'bump' })
    expect(b1.ok && b1.value === 1).toBe(true)

    // A is still warm: its counter advances instead of resetting.
    const a2 = await prefixA.call({ export: 'bump' })
    expect(a2.ok).toBe(true)
    if (!a2.ok)
      return
    expect(a2.value).toBe(2)
  })

  test('a healthy explicit budget keeps every prefix resident', async () => {
    // Memory, not instance count, decides how much stays warm: with RSS
    // far below the soft mark of a generous budget, warming a third prefix
    // evicts nothing.
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1, memoryBudgetMb: 4096 })
    await using prefixA = await sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER })
    await using prefixB = await sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER })
    await using prefixC = await sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER })

    for (const prefix of [prefixA, prefixB, prefixC]) {
      const first = await prefix.call({ export: 'bump' })
      expect(first.ok && first.value === 1).toBe(true)
    }

    // All three counters advance — nothing was evicted.
    for (const prefix of [prefixA, prefixB, prefixC]) {
      const second = await prefix.call({ export: 'bump' })
      expect(second.ok).toBe(true)
      if (second.ok)
        expect(second.value).toBe(2)
    }

    const stats = await sandbox.stats()
    expect(stats.underPressure).toBe(false)
  })

  test('hard memory pressure degrades prefix runs to cold isolates', async () => {
    // A budget far below the process's real footprint pins RSS over the
    // hard mark from the first sample: nothing may be pooled, every prefix
    // run gets a fresh cold isolate — calls still succeed, state resets
    // between calls, and nothing sits idle. Correctness never depends on
    // warmth. (Do NOT assert RSS drops — freed heap returns to the OS
    // lazily; that is what the futility check is for.)
    await using pressured = await createSandbox({ maxConcurrentRuns: 1, memoryBudgetMb: 8 })
    await using prefix = await pressured.prepare({ id: crypto.randomUUID(), code: COUNTER })

    const first = await prefix.call({ export: 'bump' })
    expect(first.ok).toBe(true)
    if (first.ok)
      expect(first.value).toBe(1)

    // A warm instance would answer 2 here; a cold one answers 1 again.
    const second = await prefix.call({ export: 'bump' })
    expect(second.ok).toBe(true)
    if (second.ok)
      expect(second.value).toBe(1)

    const stats = await pressured.stats()
    expect(stats.underPressure).toBe(true)
    expect(stats.idleInstances).toBe(0)
    expect(stats.warmInstances).toBe(0)
    expect(stats.rssBytes).toBeGreaterThan(8 * 1024 * 1024)
  })

  test('memoryBudgetMb works with uncapped isolates', async () => {
    // Under the count model this combination threw (no per-isolate cap to
    // divide by). RSS is measured, not derived, so the budget now applies
    // regardless of memoryMb.
    await using sandbox = await createSandbox({ memoryMb: 0, memoryBudgetMb: 4096 })
    const stats = await sandbox.stats()
    expect(stats.budgetBytes).toBe(4096 * 1024 * 1024)
  })

  test('a non-finite memoryBudgetMb is rejected instead of killing the child', async () => {
    // Infinity ("unlimited") would otherwise reach the child as
    // `--max-live-isolates Infinity` and surface as a socket timeout.
    await expect(
      createSandbox({ memoryBudgetMb: Number.POSITIVE_INFINITY }),
    ).rejects.toThrow(/memoryBudgetMb must be a finite number/)
    await expect(
      createSandbox({ memoryBudgetMb: Number.NaN }),
    ).rejects.toThrow(/memoryBudgetMb must be a finite number/)
  })

  test('a memoryBudgetMb of zero, negative, or under one byte is rejected', async () => {
    await expect(
      createSandbox({ memoryBudgetMb: 0 }),
    ).rejects.toThrow(/memoryBudgetMb must be a number of megabytes > 0/)
    await expect(
      createSandbox({ memoryBudgetMb: -5 }),
    ).rejects.toThrow(/memoryBudgetMb must be a number of megabytes > 0/)
    await expect(
      createSandbox({ memoryBudgetMb: 1e-7 }),
    ).rejects.toThrow(/memoryBudgetMb must be a number of megabytes > 0/)
  })

  test('the host derives the table\'s default budget and warns only on floored rows', async () => {
    // Same table as core's container.rs test. A 1 TiB host total keeps the rows independent of this machine's RAM.
    const table = readFileSync(new URL('../../../crates/core/testdata/default-budget.txt', import.meta.url), 'utf8')
    const rows = table.split('\n').filter((l) => l && !l.startsWith('#')).map((l) => l.split(/\s+/).map(Number))
    const total = vi.spyOn(os, 'totalmem').mockReturnValue(2 ** 40)
    syncBuiltinESMExports()
    try {
      for (const [limitBytes, reserveMb, budgetMb, floored] of rows) {
        const constrained = vi.spyOn(process, 'constrainedMemory').mockReturnValue(limitBytes!)
        const stderr = vi.spyOn(process.stderr, 'write')
        try {
          await using sandbox = await createSandbox({ maxConcurrentRuns: 1, hostReserveMb: reserveMb })
          const stats = await sandbox.stats()
          expect(stats.budgetBytes, `${limitBytes} ${reserveMb}`).toBe(budgetMb! * 1024 * 1024)
          const warned = stderr.mock.calls.some(([chunk]) => String(chunk).startsWith('[@iso4/sandbox] host memory'))
          expect(warned, `${limitBytes} ${reserveMb}`).toBe(floored === 1)
        } finally {
          stderr.mockRestore()
          constrained.mockRestore()
        }
      }
    } finally {
      total.mockRestore()
      syncBuiltinESMExports()
    }
  })

  test('a small-memory host floors the default budget instead of disabling it', async () => {
    // On a host at or below the 128 MB host reserve the derived default
    // goes to zero or negative — which must NOT silently disable the
    // watermarks on exactly the machines that need them (no count cap
    // backstops this case). The default floors at 64 MB.
    const constrained = vi
      .spyOn(process, 'constrainedMemory')
      .mockReturnValue(128 * 1024 * 1024)
    try {
      await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
      const stats = await sandbox.stats()
      expect(stats.budgetBytes).toBe(64 * 1024 * 1024)
    } finally {
      constrained.mockRestore()
    }
  })

  test('a huge finite budget is clamped, not passed through broken', async () => {
    // 1e15 MB in bytes exceeds 2^53 (silent rounding) and 1e21 stringifies
    // to exponential notation, which would kill the child at arg parsing
    // and surface as a socket timeout. The clamp keeps the spawn alive and
    // the mark at the JS safe-integer ceiling.
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1, memoryBudgetMb: 1e15 })
    const stats = await sandbox.stats()
    expect(stats.budgetBytes).toBe(Number.MAX_SAFE_INTEGER)
  })

  test('the cgroup-v1 "unlimited" sentinel falls back to host memory', async () => {
    // On cgroup v1 (GitHub Actions runners), constrainedMemory() reports
    // "no limit" as a sentinel near 2^63 instead of 0. Trusting it produced
    // a live cap that was a multiple of 2^32 — which the wire's u32
    // truncated to exactly 0. The default must clamp to os.totalmem().
    const constrained = vi
      .spyOn(process, 'constrainedMemory')
      .mockReturnValue(2 ** 63)
    try {
      await using sandbox = await createSandbox({ maxConcurrentRuns: 2 })
      const stats = await sandbox.stats()
      const totalMb = totalmem() / (1024 * 1024)
      // The default budget must be clamped to the host total, not the
      // sentinel; stats reports it in bytes. 80% of (total − the 128 MB
      // host reserve).
      const expected = Math.floor((totalMb - 128) * 0.8) * 1024 * 1024
      expect(stats.budgetBytes).toBe(expected)
    } finally {
      constrained.mockRestore()
    }
  })

  test('the default budget respects a container memory constraint', async () => {
    // Pretend the process runs in a 2 GB container: constrainedMemory()
    // reports the cgroup limit os.totalmem() cannot see. Budget = 80% of
    // (2048 − the 128 MB host reserve) = 1536 MB — the shedding mark the
    // runtime holds its own RSS against.
    const constrained = vi
      .spyOn(process, 'constrainedMemory')
      .mockReturnValue(2 * 1024 * 1024 * 1024)
    try {
      await using sandbox = await createSandbox({ maxConcurrentRuns: 2 })
      const stats = await sandbox.stats()
      expect(stats.budgetBytes).toBe(Math.floor((2048 - 128) * 0.8) * 1024 * 1024)
    } finally {
      constrained.mockRestore()
    }
  })

  test('a cgroup limit above the machine total derives the budget from the total', async () => {
    // 8 GiB limit on a faked 4 GiB machine: the budget base is the smaller one.
    const constrained = vi
      .spyOn(process, 'constrainedMemory')
      .mockReturnValue(8 * 1024 * 1024 * 1024)
    const total = vi.spyOn(os, 'totalmem').mockReturnValue(4 * 1024 * 1024 * 1024)
    syncBuiltinESMExports()
    try {
      await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
      const stats = await sandbox.stats()
      expect(stats.budgetBytes).toBe(Math.floor((4096 - 128) * 0.8) * 1024 * 1024)
    } finally {
      total.mockRestore()
      syncBuiltinESMExports()
      constrained.mockRestore()
    }
  })

  test('hostReserveMb moves both capacity lines', async () => {
    // The reserve is the base both lines are drawn from: the default budget
    // is 80% of what it leaves, the runtime's admission line 90%. The budget
    // half is exact against a mocked 2 GB container; the runtime reads the
    // real limit, so the line half is asserted as the difference between two
    // reserves (exact modulo the derivation's /10 floor).
    const constrained = vi
      .spyOn(process, 'constrainedMemory')
      .mockReturnValue(2 * 1024 * 1024 * 1024)
    try {
      await using lean = await createSandbox({ maxConcurrentRuns: 1, hostReserveMb: 0 })
      await using fat = await createSandbox({ maxConcurrentRuns: 1, hostReserveMb: 256 })
      const leanStats = await lean.stats()
      const fatStats = await fat.stats()
      expect(leanStats.budgetBytes).toBe(Math.floor(2048 * 0.8) * 1024 * 1024)
      expect(fatStats.budgetBytes).toBe(Math.floor((2048 - 256) * 0.8) * 1024 * 1024)
      const lineDelta = leanStats.hardLineBytes - fatStats.hardLineBytes
      expect(Math.abs(lineDelta - 0.9 * 256 * 1024 * 1024)).toBeLessThan(1024)
    } finally {
      constrained.mockRestore()
    }
  })

  test('a nonsense hostReserveMb is rejected instead of killing the child', async () => {
    // A fraction reaches the child as a fractional byte count and a negative
    // value would ADD to the container limit — both surface as an unrelated
    // socket timeout if they get that far.
    for (const bad of [12.5, -1]) {
      await expect(
        createSandbox({ hostReserveMb: bad }),
      ).rejects.toThrow(/hostReserveMb must be an integer/)
    }
  })

  test.each([
    { gib: 8, warning: 'over the 256 MB memory budget' },
    { gib: 4, warning: 'over the runtime\'s 3571 MB admission line — runs that need a new isolate fail with ERR_CAPACITY_MEMORY' },
  ])('explicit knobs that outrun the memory budget warn instead of throwing ($gib GiB)', async ({ gib, warning }) => {
    const bytes = gib * 1024 ** 3
    const options = { hostReserveMb: 128, memoryMb: 512, memoryBudgetMb: 256 }
    const lines: string[] = []
    try {
      using constrained = vi.spyOn(process, 'constrainedMemory')
      using total = vi.spyOn(os, 'totalmem')
      using stderr = vi.spyOn(process.stderr, 'write')
      constrained.mockReturnValue(bytes)
      total.mockReturnValue(bytes)
      syncBuiltinESMExports()
      stderr.mockImplementation((chunk: string | Uint8Array) => {
        lines.push(String(chunk))
        return true
      })

      // 4608 MiB exceeds the budget on both hosts but only crosses admission on 4 GiB.
      await using loud = await createSandbox({ ...options, maxConcurrentRuns: 8 })
      const warnings = lines.filter((line) => line.includes('maxConcurrentRuns'))
      expect(warnings).toEqual([
        expect.stringContaining(`maxConcurrentRuns 8 × a 576 MB heap ceiling = 4608 MB, ${warning}`),
      ])
      expect((await loud.stats()).budgetBytes).toBe(256 * 1024 * 1024)

      lines.length = 0
      await using quiet = await createSandbox(options)
      expect(lines.join('')).not.toMatch(/maxConcurrentRuns/)
      expect((await quiet.stats()).budgetBytes).toBe(256 * 1024 * 1024)
    } finally {
      syncBuiltinESMExports()
    }
  })
})

describe('saturation queues FIFO', () => {
  test('a queued call waits for the busy slot and then runs', async () => {
    // No queue knobs, deliberately: saturation always queues, and the wait
    // is bounded in practice because every run has wall/CPU limits.
    await using single = await createSandbox({ maxConcurrentRuns: 1 })
    await using prefix = await single.prepare({ id: crypto.randomUUID(), code: SLOW, globals: { hostSleep } })

    const busy = prefix.call({
      export: 'slow',
      args: [300],
      limits: { cpuTimeMs: 5_000 },
    })
    // Give the busy call a head start so it owns the only slot.
    await sleep(50)

    const queued = await prefix.call({ export: 'slow', args: [0] })
    expect(queued.ok).toBe(true)
    // The wait for the slot is on the result, outside the runtime's clocks.
    expect(queued.queueWaitMs).toBeGreaterThan(0)

    const first = await busy
    expect(first.ok).toBe(true)
    // It held the slot from the start, so it never waited for one.
    expect(first.queueWaitMs).toBeUndefined()
  })

  test('past maxQueuedRuns a run is shed with ERR_QUEUE_FULL, not queued', async () => {
    // Queue bound 0: the one slot is busy, so the next caller is refused
    // immediately as a failed result — nothing ran, telemetry is zero.
    await using single = await createSandbox({ maxConcurrentRuns: 1, maxQueuedRuns: 0 })
    await using prefix = await single.prepare({ id: crypto.randomUUID(), code: SLOW, globals: { hostSleep } })

    const busy = prefix.call({
      export: 'slow',
      args: [300],
      limits: { cpuTimeMs: 5_000 },
    })
    await sleep(50)

    const shed = await prefix.call({ export: 'slow', args: [0] })
    expect(shed.ok).toBe(false)
    if (!shed.ok) {
      expect(shed.status).toBe('failed')
      expect(shed.error.code).toBe('ERR_QUEUE_FULL')
      expect(shed.error.message).toContain('maxQueuedRuns')
      expect(shed.durationMs).toBe(0)
      // Refused at the bound, so it never waited either.
      expect(shed.queueWaitMs).toBeUndefined()
    }

    // The busy run is untouched, and a freed slot admits again.
    const first = await busy
    expect(first.ok).toBe(true)
    const after = await prefix.call({ export: 'slow', args: [0] })
    expect(after.ok).toBe(true)
  })

  test('maxQueuedRuns rejects a fractional or negative bound', async () => {
    await expect(createSandbox({ maxQueuedRuns: 1.5 })).rejects.toThrow(/maxQueuedRuns/)
    await expect(createSandbox({ maxQueuedRuns: -1 })).rejects.toThrow(/maxQueuedRuns/)
  })
})

describe('per-workload heap caps', () => {
  const HOARD = `export function hoard(mb) {
    const arrays = []
    for (let i = 0; i < mb; i++) arrays.push(new Uint8Array(1024 * 1024).fill(1))
    return arrays.length
  }`

  test('a per-prefix cap binds that prefix; siblings keep the default', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 2 })
    await using tight = await sandbox.prepare({ id: crypto.randomUUID(), code: HOARD, memoryMb: 32 })
    await using roomy = await sandbox.prepare({ id: crypto.randomUUID(), code: HOARD })

    const blown = await tight.call({ export: 'hoard', args: [64] })
    expect(blown.ok).toBe(false)
    if (!blown.ok && blown.status === 'failed')
      expect(blown.error.code).toBe('ERR_MEMORY_LIMIT')

    // Same allocation under the sandbox default (128 MB): fine.
    const fits = await roomy.call({ export: 'hoard', args: [64] })
    expect(fits.ok).toBe(true)
  })

  test('a one-off run may cap its own fresh isolate', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    const blown = await sandbox.run({
      code: `const a = []; for (let i = 0; i < 64; i++) a.push(new Uint8Array(1024 * 1024).fill(1))`,
      limits: { memoryMb: 32, wallTimeMs: 10_000, cpuTimeMs: 10_000 },
    })
    expect(blown.ok).toBe(false)
    if (!blown.ok && blown.status === 'failed')
      expect(blown.error.code).toBe('ERR_MEMORY_LIMIT')

    const fits = await sandbox.run({
      code: `const a = []; for (let i = 0; i < 64; i++) a.push(new Uint8Array(1024 * 1024).fill(1)); export default a.length`,
      limits: { wallTimeMs: 10_000, cpuTimeMs: 10_000 },
    })
    expect(fits.ok).toBe(true)
  })

  test('prefix runs still reject a per-run memoryMb; bad caps throw', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER })
    await expect(async () =>
      prefix.call({ export: 'bump', limits: { memoryMb: 64 } as never })).rejects.toThrow(/prepare\(\{ memoryMb \}\)/)
    await expect(sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER, memoryMb: 1.5 })).rejects.toThrow(/memoryMb/)
    await expect(sandbox.run({ code: '1', limits: { memoryMb: -1 } })).rejects.toThrow(/memoryMb/)
  })
})

describe('two heap lines', () => {
  /// Allocates `mb` MB of external `ArrayBuffer` bytes and drops them — the
  /// budget allocator charges those against the hard line, so this probes
  /// where the terminating cap sits without retaining anything.
  const PEAK = `export function peak(mb) {
    const a = []
    for (let i = 0; i < mb; i++) a.push(new Uint8Array(1024 * 1024).fill(1))
    return a.length
  }`

  /// Retains V8-heap objects across calls, so the instance's memory grows
  /// the way a leaking prefix's does. Objects on purpose: buffers count
  /// toward the same lines too (see 'one limit' below). Number arrays, not
  /// `repeat()` strings (V8 does not materialise those eagerly): one
  /// 128K-element array of smis is ~1 MB of heap.
  const LEAK = `let n = 0
const kept = []
export function grow(mb) {
  n++
  for (let i = 0; i < mb; i++) kept.push(new Array(1024 * 128).fill(i))
  return n
}`

  test('a one-off gets no band — its memoryMb is enforced exactly', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // A fresh isolate is never reused, so there is nothing to retire and no
    // reason to loosen the number: 64 means dead at 64.
    const blown = await sandbox.run({
      code: 'const a = []\n'
        + 'for (let i = 0; i < 70; i++) a.push(new Uint8Array(1024 * 1024).fill(1))',
      limits: { memoryMb: 64, wallTimeMs: 20_000, cpuTimeMs: 20_000 },
    })
    expect(blown.ok).toBe(false)
    if (!blown.ok && blown.status === 'failed')
      expect(blown.error.code).toBe('ERR_MEMORY_LIMIT')

    const fits = await sandbox.run({
      code: 'const a = []\n'
        + 'for (let i = 0; i < 40; i++) a.push(new Uint8Array(1024 * 1024).fill(1))\n'
        + 'export default a.length',
      limits: { memoryMb: 64, wallTimeMs: 20_000, cpuTimeMs: 20_000 },
    })
    expect(fits.ok).toBe(true)
  })

  test('a prefix instance does get the band above its retirement line', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // 64 MB retires at 64 and terminates at 64 + round(sqrt(8 × 64)) = 87,
    // so a run peaking at ~70 MB completes; the instance is retired for it
    // rather than the run being killed.
    await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: PEAK, memoryMb: 64 })
    const peaked = await prefix.call({
      export: 'peak',
      args: [70],
      limits: { wallTimeMs: 20_000, cpuTimeMs: 20_000 },
    })
    expect(peaked.ok).toBe(true)

    // Past the band, the hard line still terminates.
    const blown = await prefix.call({
      export: 'peak',
      args: [200],
      limits: { wallTimeMs: 20_000, cpuTimeMs: 20_000 },
    })
    expect(blown.ok).toBe(false)
    if (!blown.ok && blown.status === 'failed')
      expect(blown.error.code).toBe('ERR_MEMORY_LIMIT')
  })

  test('an instance over the soft line is retired, and no run fails for it', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // Wide band: the soft line is what fires, the hard line is never near.
    await using leaky = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: LEAK,
      memoryMb: { soft: 32, hard: 512 },
    })

    // Each call retains ~40 MB, so every finish is above the soft line.
    // `n` is module state: it counts calls on THIS instance, so a reset
    // to 1 is the retirement becoming visible.
    const seen: number[] = []
    for (let i = 0; i < 3; i++) {
      const r = await leaky.call({
        export: 'grow',
        args: [40],
        limits: { wallTimeMs: 20_000, cpuTimeMs: 20_000 },
      })
      expect(r.ok).toBe(true)
      if (r.ok)
        seen.push(r.value as number)
    }
    // Nothing failed — the retirement is silent — and the third call
    // landed on a fresh instance after two consecutive crossings.
    expect(seen.slice(0, 2)).toEqual([1, 2])
    expect(seen[2]).toBe(1)
  })

  test('a hard-line-only cap never retires, however much it retains', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    await using leaky = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: LEAK,
      memoryMb: { hard: 512 },
    })
    const seen: number[] = []
    for (let i = 0; i < 3; i++) {
      const r = await leaky.call({
        export: 'grow',
        args: [40],
        limits: { wallTimeMs: 20_000, cpuTimeMs: 20_000 },
      })
      expect(r.ok).toBe(true)
      if (r.ok)
        seen.push(r.value as number)
    }
    expect(seen).toEqual([1, 2, 3])
  })

  test('the two-line form is rejected where it could not act', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // A one-off isolate is never reused, so a soft line has nothing to retire.
    await expect(
      sandbox.run({ code: '1', limits: { memoryMb: { hard: 64 } as never } }),
    ).rejects.toThrow(/number of megabytes/)
    // A soft line at or above the hard line could never fire first.
    await expect(
      sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER, memoryMb: { soft: 64, hard: 64 } }),
    ).rejects.toThrow(/must be below/)
    // `hard: 0` would leave V8 with no limit at all — a fatal process OOM.
    await expect(
      sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER, memoryMb: { soft: 32, hard: 0 } }),
    ).rejects.toThrow(/write memoryMb: 0 for uncapped/)
  })
})

describe('one limit: objects plus buffers together', () => {
  /// `obj` MB of flat string plus `buf` MB of `Uint8Array`, both held in
  /// place of the last ones (doubling from 5 MB: `obj` is 0, 5, 10, 20 or 40).
  const hold = (obj: number, buf: number): string => `
    globalThis.keep = null
    let s = ''
    if (${obj} > 0) {
      s = 'x'.repeat(5 * 1024 * 1024)
      while (s.length < ${obj} * 1024 * 1024) s = s + s
      s.charCodeAt(s.length - 1)
    }
    globalThis.keep = [s, new Uint8Array(${buf} * 1024 * 1024)]`
  const LIMITS = { wallTimeMs: 20_000, cpuTimeMs: 20_000 }

  test('a one-off fails holding objects plus buffers over memoryMb, each alone passes', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    const run = (code: string) => sandbox.run({ code, limits: { memoryMb: 64, ...LIMITS } })

    expect((await run(hold(40, 0))).ok).toBe(true)
    expect((await run(hold(0, 40))).ok).toBe(true)
    const both = await run(hold(40, 40))
    expect(both).toMatchObject({ ok: false, status: 'failed', error: { code: 'ERR_MEMORY_LIMIT' } })
  })

  test('a prefix between the lines in total succeeds and retires; over the hard line it fails', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // memoryMb 64: soft 64, hard 64 + round(sqrt(8 × 64)) = 87. The first
    // call on an instance allocates ~72 MB and every call ends holding it.
    await using between = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `let n = 0
export function hold() { if (!globalThis.keep) { ${hold(40, 32)} } return ++n }`,
      memoryMb: 64,
    })
    // Over the soft line, under the hard one: nobody fails, and `n` resets
    // to 1 once two finishes in a row retired the instance.
    const seen: number[] = []
    for (let i = 0; i < 3; i++) {
      const r = await between.call({ export: 'hold', limits: LIMITS })
      expect(r.ok).toBe(true)
      if (r.ok)
        seen.push(r.value as number)
    }
    expect(seen).toEqual([1, 2, 1])

    // ~96 MB in total, each part under 87.
    await using over = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `export function hold() { ${hold(40, 56)}; return 1 }`,
      memoryMb: 64,
    })
    const blown = await over.call({ export: 'hold', limits: LIMITS })
    expect(blown).toMatchObject({ ok: false, status: 'failed', error: { code: 'ERR_MEMORY_LIMIT' } })
  })

  test('a one-off ending over the hard line in dropped buffers passes after the hard-line collection', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // 60 MB of buffers, then 40 MB of objects, each dropped before the next:
    // ~100 MB at the turn's end against 64, nearly all garbage. Live memory
    // stays under the line, so a check mid-step only collects.
    const r = await sandbox.run({
      code: `let bufs = [new Uint8Array(30 << 20), new Uint8Array(30 << 20)]
bufs = null
${hold(40, 0)}
globalThis.keep = null
export default 1`,
      limits: { memoryMb: 64, ...LIMITS },
    })
    expect(r.ok).toBe(true)
  })

  test('a one-off holding live memory over the hard line mid-step fails', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // 60 MB of buffers and 40 MB of objects alive, then a spin only the
    // memory check can end (the CPU limit would be another code).
    const r = await sandbox.run({
      code: `let bufs = [new Uint8Array(30 << 20), new Uint8Array(30 << 20)]
${hold(40, 0)}
for (;;) bufs[0][0]++
export default 1`,
      limits: { memoryMb: 64, wallTimeMs: 10_000, cpuTimeMs: 5_000 },
    })
    expect(r).toMatchObject({ ok: false, status: 'failed', error: { code: 'ERR_MEMORY_LIMIT' } })
  })

  test('a warm call that drops a buffer each time is never failed or retired for it', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // memoryMb 32: soft 32, hard 48. Each call drops 10 MB of buffer.
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `let n = 0
export function churn() { new Uint8Array(10 << 20).fill(1); return ++n }`,
      memoryMb: 32,
    })
    const seen: number[] = []
    for (let i = 0; i < 12; i++) {
      const r = await prefix.call({ export: 'churn', limits: LIMITS })
      expect(r).toMatchObject({ ok: true })
      expect(r.memoryBytes).toBeTypeOf('number')
      expect(r.memoryBytes).toBeLessThanOrEqual(32 * 1024 * 1024)
      if (r.ok)
        seen.push(r.value as number)
    }
    expect(seen).toEqual(Array.from({ length: 12 }, (_, i) => i + 1))
  })

  test('a resized buffer counts at its new size against memoryMb', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    const grown = (mb: number) => sandbox.run({
      code: `${hold(40, 0)}
globalThis.grown = new ArrayBuffer(1 << 20, { maxByteLength: 64 << 20 })
grown.resize(${mb} << 20)
export default grown.byteLength`,
      limits: { memoryMb: 64, ...LIMITS },
    })
    expect((await grown(20)).ok).toBe(true)
    const r = await grown(40)
    expect(r).toMatchObject({ ok: false, status: 'failed', error: { code: 'ERR_MEMORY_LIMIT' } })
  })

  test('an uncapped run holding large buffers passes', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    const r = await sandbox.run({
      code: `${hold(40, 128)}\nexport default 1`,
      limits: { memoryMb: 0, ...LIMITS },
    })
    expect(r.ok).toBe(true)
  })

  test('a 40 GiB buffer is a catchable RangeError, not a dead child', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // V8 CHECKs on a 32 GiB external change; the size cap stops the buffer
    // first: the hard line, or 32 GiB - 1 uncapped.
    const code = `let r = 'none'
try { globalThis.b = new ArrayBuffer(40 * 1024 ** 3); r = 'ok' } catch (e) { r = e.name }
export default r`
    for (const memoryMb of [128, 0]) {
      const r = await sandbox.run({ code, limits: { memoryMb, ...LIMITS } })
      expect(r).toMatchObject({ ok: true, exports: { default: 'RangeError' } })
    }
    const after = await sandbox.run({ code: 'export default 2', limits: LIMITS })
    expect(after.ok).toBe(true)
  })

  test('a resizable buffer grown in one step is stopped while the step runs', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    // memoryMb 128: hard 160. Growth bypasses the allocator.
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `export function grow() {
  globalThis.keep = new Uint8Array(100 << 20)
  let ab = new ArrayBuffer(1 << 20, { maxByteLength: 150 << 20 })
  ab.resize(150 << 20)
  const u = new Uint8Array(ab)
  for (let i = 0; i < u.length; i++) u[i] = 1
  ab = null
  return u.length
}`,
      memoryMb: 128,
    })
    const r = await prefix.call({ export: 'grow', limits: LIMITS })
    expect(r).toMatchObject({ ok: false, status: 'failed', error: { code: 'ERR_MEMORY_LIMIT' } })
  })
})

describe('prefix-aware acquire', () => {
  // The number of instances that three calls waiting on the host take.
  const instancesOfThreeWaiting = async (): Promise<number> => {
    // Each call waits on the host until released.
    const held: Array<() => void> = []
    const callers: number[] = []
    const hold = (caller: number): Promise<void> => new Promise<void>((resolve) => {
      callers.push(caller)
      held.push(resolve)
    })
    // A call that ends without calling the host fails the test at once.
    const waitHeld = async (n: number, call: Promise<unknown>): Promise<void> => {
      let ended = false
      const end = (): void => {
        ended = true
      }
      call.then(end, end)
      while (held.length < n) {
        expect(ended).toBe(false)
        await sleep(5)
      }
    }
    await using sandbox = await createSandbox({ maxConcurrentRuns: 4 })
    await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: SLOW, globals: { hostSleep: hold } })

    const seed = prefix.call({ export: 'slow', args: [0] })
    await waitHeld(1, seed)
    held.shift()?.()
    expect(await seed).toMatchObject({ ok: true, value: 1 })

    const batch = []
    let instances: number
    try {
      for (let i = 0; i < 3; i++) {
        const call = prefix.call({ export: 'slow', args: [i + 1], limits: { cpuTimeMs: 5_000 } })
        batch.push(call)
        await waitHeld(i + 1, call)
      }
      const stats = await sandbox.stats()
      expect(stats.activeRuns).toBe(3)
      instances = stats.warmInstances
      expect([1, 2, 3]).toContain(instances)
      expect(Object.values(stats.prefixes)[0]?.busy).toBe(instances)
    } finally {
      // A failed expect must not leave calls held, or disposal hangs.
      for (const release of held)
        release()
    }
    for (const result of await Promise.all(batch))
      expect(result).toMatchObject({ ok: true, value: 1 })
    // The seed, then each call of the batch once.
    expect(callers).toEqual([0, 1, 2, 3])
    return instances
  }

  test('waiting-heavy concurrent runs share one instance', async () => {
    // Each run starts once the earlier ones called the host. The instance may
    // still be closing the turn that made the call, which the host cannot see:
    // a run then opens an isolate, else it joins the instance.
    let instances = 0
    for (let attempt = 0; attempt < 5 && instances !== 1; attempt++)
      instances = await instancesOfThreeWaiting()
    expect(instances).toBe(1)
  }, 60_000)
})

describe('lazy connections', () => {
  test('connections open on demand and are kept for reuse', async () => {
    // createSandbox opens no run socket up front:
    // only the stats control connection exists at creation (not counted in
    // openConnections), so a fresh sandbox reports zero run connections
    // however large the admission cap is.
    await using sandbox = await createSandbox({ maxConcurrentRuns: 8 })
    expect((await sandbox.stats()).openConnections).toBe(0)

    const first = await sandbox.run({ code: 'export default 1' })
    expect(first.ok).toBe(true)
    expect((await sandbox.stats()).openConnections).toBe(1)

    // A second sequential run reuses the idle connection instead of
    // opening another.
    const second = await sandbox.run({ code: 'export default 2' })
    expect(second.ok).toBe(true)
    expect((await sandbox.stats()).openConnections).toBe(1)
  })

  test('concurrent runs multiplex on one connection until its run cap', async () => {
    // Frames route by run id, so concurrent runs share a connection instead
    // of opening one each — 4 overlapping calls (the per-connection cap)
    // ride the single connection prepare() opened.
    await using sandbox = await createSandbox({ maxConcurrentRuns: 8 })
    await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: SLOW, globals: { hostSleep } })

    const four = await Promise.all(Array.from({ length: 4 }, () =>
      prefix.call({ export: 'slow', args: [150], limits: { cpuTimeMs: 5_000 } })))
    for (const r of four)
      expect(r.ok).toBe(true)
    expect((await sandbox.stats()).openConnections).toBe(1)

    // One past the cap opens exactly one more connection — demand over the
    // cap, never one socket per run and never the admission cap of 8.
    const five = await Promise.all(Array.from({ length: 5 }, () =>
      prefix.call({ export: 'slow', args: [150], limits: { cpuTimeMs: 5_000 } })))
    for (const r of five)
      expect(r.ok).toBe(true)
    expect((await sandbox.stats()).openConnections).toBe(2)
  })

  test('a run with pending waitUntil work frees its slot at the Result', async () => {
    // Background grace work must not hold admission capacity. With ONE
    // slot, run B can only execute while A's waitUntil work is still parked
    // if A's slot freed at its Result.
    await using sandbox = await createSandbox({ maxConcurrentRuns: 1 })

    let releaseAudit: () => void = () => {}
    const gate = new Promise<void>((resolve) => {
      releaseAudit = resolve
    })
    let auditDone = false

    const a = await sandbox.run({
      code: `
        waitUntil((async () => { await audit() })())
        export default 'a'
      `,
      globals: {
        audit: async () => {
          await gate
          auditDone = true
        },
      },
    })
    expect(a.ok).toBe(true)

    // A's grace work is still parked on the gated handler; B must run.
    const b = await sandbox.run({ code: 'export default "b"' })
    expect(b.ok).toBe(true)
    expect(auditDone).toBe(false)

    releaseAudit()
    if (a.ok) {
      const report = await a.waitUntil!
      expect(report.status).toBe('settled')
    }
    expect(auditDone).toBe(true)
  })

  test('passing the removed maxIsolates knob throws with the replacement named', async () => {
    await expect(

      createSandbox({ maxIsolates: 2 } as any),
    ).rejects.toThrow(/maxIsolates was removed.*maxConcurrentRuns/)
  })

  test('a nonsense maxConcurrentRuns is rejected instead of deadlocking', async () => {
    // 0 or a negative value would queue every run forever, and a fractional
    // value admits more runs than documented — all three throw before the
    // child is even spawned.
    for (const bad of [0, -1, 1.5]) {
      await expect(
        createSandbox({ maxConcurrentRuns: bad }),
      ).rejects.toThrow(/maxConcurrentRuns must be an integer/)
    }
  })
})

describe('stats()', () => {
  test('reports idle warm instances and their measured heap', async () => {
    await using sandbox = await createSandbox({ maxConcurrentRuns: 2 })
    await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: COUNTER })
    const warm = await prefix.call({ export: 'bump' })
    expect(warm.ok).toBe(true)

    const stats = await sandbox.stats()
    expect(stats.activeRuns).toBe(0)
    expect(stats.queueDepth).toBe(0)
    expect(stats.warmInstances).toBe(1)
    expect(stats.idleInstances).toBe(1)
    expect(stats.idleMemoryBytes).toBeGreaterThan(0)
    // The watermark signal is visible — the mark, a real RSS reading,
    // and no pressure with a healthy default budget on an idle sandbox.
    expect(stats.budgetBytes).toBeGreaterThan(0)
    expect(stats.rssBytes).toBeGreaterThan(1024 * 1024)
    expect(stats.underPressure).toBe(false)
    expect(stats.prefixes[prefix.id]).toEqual({ idle: 1, busy: 0 })
  })

  test('answers during saturation and sees the busy instance', async () => {
    // The control connection is not a pool slot: with the only slot held by
    // a running call, stats() must still answer — that is its whole point.
    await using single = await createSandbox({ maxConcurrentRuns: 1 })
    await using prefix = await single.prepare({ id: crypto.randomUUID(), code: SLOW, globals: { hostSleep } })

    const busy = prefix.call({
      export: 'slow',
      args: [500],
      limits: { cpuTimeMs: 5_000 },
    })
    await sleep(100)

    const stats = await single.stats()
    expect(stats.activeRuns).toBe(1)
    expect(stats.prefixes[prefix.id]?.busy).toBe(1)

    const first = await busy
    expect(first.ok).toBe(true)
  })

  test('counts a running one-off in activeRuns', async () => {
    await using dual = await createSandbox({ maxConcurrentRuns: 2 })
    const busy = dual.run({
      globals: { hostSleep },
      code: 'await hostSleep(500)\nexport default 1',
      limits: { cpuTimeMs: 5_000 },
    })
    await sleep(100)

    const stats = await dual.stats()
    expect(stats.activeRuns).toBe(1)
    expect(stats.warmInstances).toBe(0)

    const done = await busy
    expect(done.ok).toBe(true)
  })
})
