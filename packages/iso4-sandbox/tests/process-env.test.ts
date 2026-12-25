/**
 * `process.env` and the `process` global, end to end against the runtime.
 */

import { afterAll, beforeAll, describe, expect, test } from 'vitest'
import { createSandbox } from '../src/index.js'
import type { Sandbox } from '../src/types.js'

let sandbox: Sandbox

beforeAll(async () => {
  sandbox = await createSandbox()
})

afterAll(async () => {
  await sandbox?.dispose()
})

describe('process in a one-off run', () => {
  test('process exists, is non-enumerable, and env defaults to empty', async () => {
    const result = await sandbox.run({
      code: `export default [
        typeof process,
        Object.keys(globalThis).includes('process'),
        JSON.stringify(process.env),
      ]`,
    })
    expect(result).toMatchObject({ ok: true, exports: { default: ['object', false, '{}'] } })
  })

  test('run({ env }) is a writable copy whose writes coerce to strings', async () => {
    const env = { API_URL: 'https://example.test', GONE: 'x', ÜNÏ: '🦀', __proto__: null } as unknown as Record<string, string>
    const result = await sandbox.run({
      code: `process.env.N = 42
        delete process.env.GONE
        export default { ...process.env }`,
      env,
    })
    expect(result).toMatchObject({
      ok: true,
      exports: { default: { API_URL: 'https://example.test', ÜNÏ: '🦀', N: '42' } },
    })
    expect(env['GONE']).toBe('x')
    expect(env['N']).toBeUndefined()
  })

  test('node:process is the global', async () => {
    const result = await sandbox.run({
      code: `import process from 'node:process'
        export default [process === globalThis.process, process.platform, process.versions]`,
    })
    expect(result).toMatchObject({ ok: true, exports: { default: [true, 'linux', undefined] } })
  })

  test('process.exit fails the run with ERR_PROCESS_EXIT, past try/catch', async () => {
    const result = await sandbox.run({
      code: 'try { process.exit(5) } catch {} finally { console.log("no") }; export default 1',
    })
    expect(result).toMatchObject({
      status: 'failed',
      error: { code: 'ERR_PROCESS_EXIT', message: 'process.exit(5) was called; the run was terminated' },
      stdout: [],
    })
  })

  test('process is a reserved global name', async () => {
    await expect(sandbox.run({
      code: 'export default 1',
      globals: { process: { kind: 'data', value: { env: {} } } },
    })).rejects.toMatchObject({ code: 'ERR_RESERVED_NAME' })
  })
})

test('env that is not an object of well-formed strings is refused', async () => {
  const code = 'export default 1'
  await expect(sandbox.run({ code, env: ['x'] as unknown as Record<string, string> })).rejects.toThrow('env must be an object of strings')
  await expect(sandbox.run({ code, env: Object.setPrototypeOf(['x'], null) as Record<string, string> })).rejects.toThrow('env must be an object of strings')
  await expect(sandbox.run({ code, env: new Map([['A', '1']]) as unknown as Record<string, string> })).rejects.toThrow('env must be an object of strings')
  await expect(sandbox.run({ code, env: { [Symbol('s')]: 'x' } as unknown as Record<string, string> })).rejects.toThrow('symbol keys')
  await expect(sandbox.run({ code, env: { A: 'x\uD800' } })).rejects.toThrow('lone surrogate')
  await expect(sandbox.run({ code, env: { 'k\uD800': 'x' } })).rejects.toThrow('lone surrogate')
})

test('process.env crosses to the host only as a copy', async () => {
  await using prefix = await sandbox.prepare({
    id: crypto.randomUUID(),
    code: 'export const live = () => process.env; export const copy = () => ({ ...process.env })',
    env: { A: '1' },
  })
  expect(await prefix.call({ export: 'live' })).toMatchObject({ ok: false, error: { code: 'ERR_EXPORT_NOT_SERIALIZABLE' } })
  expect(await prefix.call({ export: 'copy' })).toMatchObject({ ok: true, value: { A: '1' } })
})

test('a module read by readExports() sees an empty env', async () => {
  const { exports } = await sandbox.readExports({ code: 'export default JSON.stringify(process.env)' })
  expect(exports['default']).toBe('{}')
})

test('a non-string env value is refused by run(), prepare() and call()', async () => {
  const env = { N: 42 } as unknown as Record<string, string>
  const message = /env\['N'\] must be a string, got number/
  await expect(sandbox.run({ code: 'export default 1', env })).rejects.toThrow(message)
  await expect(sandbox.prepare({ id: crypto.randomUUID(), code: '', env })).rejects.toThrow(message)
  await using prefix = await sandbox.prepare({ id: crypto.randomUUID(), code: 'export default () => 1' })
  await expect(prefix.call({ export: 'default', env })).rejects.toThrow(message)
})

describe('env on a prefix', () => {
  test('the prefix env is the fallback; a call env replaces it as a whole', async () => {
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `
        const atPrefix = process.env.A
        export default () => [atPrefix, process.env.A ?? null, process.env.B ?? null]
      `,
      env: { A: '1', B: '1' },
    })
    expect(await prefix.call({ export: 'default' })).toMatchObject({ ok: true, value: ['1', '1', '1'] })
    expect(await prefix.call({ export: 'default', env: { A: '2' } })).toMatchObject({ ok: true, value: ['1', '2', null] })
    expect(await prefix.call({ export: 'default', env: {} })).toMatchObject({ ok: true, value: ['1', null, null] })
    expect(await prefix.call({ export: 'default' })).toMatchObject({ ok: true, value: ['1', '1', '1'] })
  })

  test('writes stay in their run, and prefix writes never reach a run', async () => {
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `
        process.env.A = 'setup'
        export const write = () => { process.env.A = 'dirty'; return process.env.A }
        export const read = () => process.env.A
      `,
      env: { A: 'clean' },
    })
    expect(await prefix.call({ export: 'write' })).toMatchObject({ ok: true, value: 'dirty' })
    expect(await prefix.call({ export: 'read' })).toMatchObject({ ok: true, value: 'clean' })
  })

  test('a reference the prefix keeps to process.env follows the call', async () => {
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `
        const { env } = process
        export const write = () => { env.LEAK = 'x'; return env.A }
        export const read = () => [env.A, env.LEAK ?? null]
      `,
      env: { A: 'prefix' },
    })
    expect(await prefix.call({ export: 'write', env: { A: 'a' } })).toMatchObject({ ok: true, value: 'a' })
    expect(await prefix.call({ export: 'read', env: { A: 'b' } })).toMatchObject({ ok: true, value: ['b', null] })
    expect(await prefix.call({ export: 'read' })).toMatchObject({ ok: true, value: ['prefix', null] })
  })

  test('co-resident calls each keep their own env across awaits', async () => {
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `export default async () => {
        const before = process.env.T
        await pause()
        return [before, process.env.T]
      }`,
      globals: {
        pause: () => new Promise<void>((resolve) => {
          setTimeout(resolve, 50)
        }),
      },
    })
    const tenants = ['a', 'b', 'c', 'd', 'e', 'f']
    const results = await Promise.all(tenants.map((T) => prefix.call({ export: 'default', env: { T } })))
    expect(results.map((r) => r.ok && r.value)).toEqual(tenants.map((t) => [t, t]))
  })

  test('process.exit resets co-resident calls with cause "exit"', async () => {
    let arrived!: () => void
    const waiting = new Promise<void>((resolve) => {
      arrived = resolve
    })
    let release!: () => void
    const released = new Promise<void>((resolve) => {
      release = resolve
    })
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `
        export const idle = () => hold()
        export const quit = () => process.exit(3)
        export const quick = () => 1
      `,
      globals: {
        hold: async () => {
          arrived()
          await released
        },
      },
    })
    try {
      expect(await prefix.call({ export: 'quick' })).toMatchObject({ ok: true })
      const neighbor = prefix.call({ export: 'idle' })
      await waiting
      expect(await prefix.call({ export: 'quit' })).toMatchObject({ ok: false, error: { code: 'ERR_PROCESS_EXIT' } })
      expect(await neighbor).toMatchObject({ ok: false, error: { code: 'ERR_INSTANCE_RESET', resetCause: 'exit' } })
      expect(prefix.status).toBe('ready')
      expect(await prefix.call({ export: 'quick' })).toMatchObject({ ok: true, value: 1 })
    } finally {
      release()
    }
  })

  test('process.exit in prefix code breaks the prefix', async () => {
    await using prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: 'process.exit(); export default () => 1',
    })
    expect(await prefix.call({ export: 'default' })).toMatchObject({
      ok: false,
      error: { code: 'ERR_PROCESS_EXIT', stage: 'prefix' },
    })
    await expect(prefix.call({ export: 'default' })).rejects.toMatchObject({ code: 'ERR_PREFIX_BROKEN' })
  })

  test('a prefix broken by process.exit recovers when its id is prepared again with the same env', async () => {
    const id = crypto.randomUUID()
    // Exits on the first cold start only: the clock passes `until` before the rebuild.
    const until = Date.now() + 1000
    const code = `if (Date.now() < ${until}) process.exit(1); export default () => process.env.A`
    await using broken = await sandbox.prepare({ id, code, env: { A: '1' } })
    expect(await broken.call({ export: 'default' })).toMatchObject({ ok: false, error: { code: 'ERR_PROCESS_EXIT', stage: 'prefix' } })
    await expect(sandbox.prepare({ id, code, env: { A: '2' } })).rejects.toMatchObject({ code: 'ERR_PREFIX_ID_TAKEN' })
    await new Promise((resolve) => {
      setTimeout(resolve, Math.max(0, until - Date.now()) + 50)
    })
    await using again = await sandbox.prepare({ id, code, env: { A: '1' } })
    expect(await again.call({ export: 'default' })).toMatchObject({ ok: true, value: '1' })
  })
})
