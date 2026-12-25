/**
 * No text of the caller's code, arguments, errors or console output reaches
 * the child's stderr, at the most verbose level: every one of them carries a
 * marker here, and the lines about those runs must not.
 */

import type { ChildProcess, SpawnOptions } from 'node:child_process'
import { once } from 'node:events'
import process from 'node:process'
import { describe, expect, test, vi } from 'vitest'
import { createSandbox } from '../src/index.js'
import type { RunResult } from '../src/index.js'

const children: ChildProcess[] = []

vi.mock('node:child_process', async (importOriginal) => {
  const original = await importOriginal<typeof import('node:child_process')>()
  return {
    ...original,
    // As the sandbox spawns it, with stderr readable here.
    spawn: (command: string, args: string[], options: SpawnOptions) => {
      const child = original.spawn(command, args, { ...options, stdio: ['ignore', 'ignore', 'pipe'] })
      children.push(child)
      return child
    },
  }
})

const MARK = 'MARKER_7f3a'

// Runs `use` against a sandbox logging at `trace`; returns the child's stderr lines.
async function traceLines(use: (sandbox: Awaited<ReturnType<typeof createSandbox>>) => Promise<void>): Promise<string[]> {
  const previous = process.env['ISO4_LOG']
  process.env['ISO4_LOG'] = 'trace'
  const sandbox = await createSandbox({ maxConcurrentRuns: 4 }).finally(() => {
    if (previous === undefined)
      delete process.env['ISO4_LOG']
    else
      process.env['ISO4_LOG'] = previous
  })
  const stderr = children.at(-1)!.stderr!
  let text = ''
  stderr.setEncoding('utf8').on('data', (chunk: string) => {
    text += chunk
  })
  const ended = once(stderr, 'end')
  try {
    await use(sandbox)
    // A run's line is written after its result went out.
    await vi.waitFor(() => expect(text).toContain('kind=prefix prefix_id=last '), { timeout: 10_000 })
  } finally {
    await sandbox.dispose()
  }
  await ended
  return text.split('\n').filter((line) => line !== '')
}

function code(result: RunResult | { ok: boolean, error?: { code: string } }): string {
  return result.ok ? 'ok' : (result as { error: { code: string } }).error.code
}

describe('log lines at trace', () => {
  test('carry no code, arguments, error messages or console output', async () => {
    const seen: string[] = []
    const lines = await traceLines(async (sandbox) => {
      const globals = {
        DATA: { kind: 'data' as const, value: `${MARK} data` },
        ask: async (text: unknown) => `${MARK} answer to ${String(text)}`,
        fail: async () => {
          throw Object.assign(new Error(`${MARK} host error`), { detail: `${MARK} host field` })
        },
      }
      const oneoffs = [
        // Console output, a bridge call's arguments and answer, a result.
        `console.log('${MARK}'); console.error('${MARK}'); export default await ask('${MARK}' + DATA)`,
        // Thrown: name, message, stack, fields, cause.
        `const e = new Error('${MARK}', { cause: '${MARK}' }); e.name = '${MARK}'; e.code = '${MARK}'; e.more = '${MARK}'; throw e`,
        `function ${MARK}() { throw '${MARK}' }; ${MARK}()`,
        `export default ${MARK} (((`,
        `import '${MARK}'`,
        `await fail('${MARK}')`,
        `export default () => '${MARK}'`,
        `export default '${MARK}'; Promise.reject(new Error('${MARK}'))`,
        // Error fields over their limit are dropped with a warn line.
        `throw Object.assign(new Error('x'), { big: '${MARK}'.repeat(200_000) })`,
      ]
      for (const source of oneoffs)
        seen.push(code(await sandbox.run({ code: source, filename: `${MARK}.js`, globals })))

      const controller = new AbortController()
      const aborted = sandbox.run({
        code: `await wait('${MARK}')`,
        globals: {
          wait: async () => {
            controller.abort(new Error(MARK))
            await new Promise(() => {})
          },
        },
        signal: controller.signal,
      })
      seen.push(code(await aborted))

      const prefix = await sandbox.prepare({
        id: 'calls',
        code: `export const echo = (x) => { console.log(x); return x }
          export const boom = (x) => { throw new Error(x) }
          export const host = (x) => ask(x)`,
        globals,
      })
      for (const target of ['echo', 'boom', 'host', MARK])
        seen.push(code(await prefix.call({ export: target, args: [`${MARK} argument`] })))

      const broken = await sandbox.prepare({ id: 'broken', code: `throw new Error('${MARK}')` })
      seen.push(code(await broken.call({ export: 'default' })))

      const last = await sandbox.prepare({ id: 'last', code: 'export default () => 1' })
      seen.push(code(await last.call({ export: 'default' })))
      await prefix.dispose()
    })

    expect(seen).toMatchInlineSnapshot(`
      [
        "ok",
        "ERR_USER_CODE",
        "ERR_USER_CODE",
        "ERR_USER_CODE",
        "ERR_MODULE_NOT_FOUND",
        "ERR_HOST_BRIDGE",
        "ok",
        "ok",
        "ERR_USER_CODE",
        "ERR_ABORTED",
        "ok",
        "ERR_USER_CODE",
        "ok",
        "ERR_CALL_TARGET_NOT_FOUND",
        "ERR_USER_CODE",
        "ok",
      ]
    `)
    // The lines about all of that were written.
    for (const start of ['run ', 'prefix stored ', 'prefix broken ', 'prefix disposed ', 'dropping '])
      expect(lines.some((line) => line.startsWith(`[iso4-v8] ${start}`)), `${start}in\n${lines.join('\n')}`).toBe(true)
    expect(lines.filter((line) => line.startsWith('[iso4-v8] run run_id='))).toHaveLength(seen.length)
    expect(lines.filter((line) => line.includes('MARKER'))).toEqual([])
    // Nothing but the runtime's own lines.
    expect(lines.filter((line) => !line.startsWith('[iso4-v8] '))).toEqual([])
  }, 60_000)
})
