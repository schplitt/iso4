/**
 * The child's OS sandbox (DESIGN.md §1.2), checked against the real binary:
 * its startup line, the off switch, and that local time reads the same with
 * the sandbox on and off.
 */

import { spawn } from 'node:child_process'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import process from 'node:process'
import { describe, expect, test, vi } from 'vitest'
import { resolveRuntimeBinary } from '../src/binary.js'
import { createSandbox } from '../src/index.js'

const linux = process.platform === 'linux'

// Starts the binary with exactly `env` and returns its sandbox line.
async function sandboxLine(env: Record<string, string>): Promise<string> {
  const dir = await mkdtemp(join(tmpdir(), 'iso4-os-sandbox-'))
  const child = spawn(resolveRuntimeBinary(), ['--socket', join(dir, 'runtime.sock'), '--id', '1'], {
    env,
    stdio: ['ignore', 'ignore', 'pipe'],
  })
  try {
    let stderr = ''
    return await new Promise<string>((resolve, reject) => {
      child.stderr.setEncoding('utf8')
      child.stderr.on('data', (chunk: string) => {
        stderr += chunk
        const line = stderr.split('\n').slice(0, -1).find((l) => l.startsWith('[iso4-v8] sandbox '))
        if (line !== undefined)
          resolve(line)
      })
      child.once('exit', (code, signal) => reject(new Error(`exited (${code}, ${signal}) before a sandbox line:\n${stderr}`)))
    })
  } finally {
    child.kill()
    await rm(dir, { recursive: true, force: true })
  }
}

// Time zone facts from one run, with `env` set while the child starts.
async function localTime(env: Record<string, string | undefined>): Promise<unknown[]> {
  const previous = Object.fromEntries(Object.keys(env).map((name) => [name, process.env[name]]))
  const apply = (values: Record<string, string | undefined>): void => {
    for (const [name, value] of Object.entries(values)) {
      if (value === undefined)
        delete process.env[name]
      else
        process.env[name] = value
    }
  }
  apply(env)
  const sandbox = await createSandbox({ maxConcurrentRuns: 1 }).finally(() => apply(previous))
  try {
    const result = await sandbox.run({
      code: `export default [
        Intl.DateTimeFormat().resolvedOptions().timeZone,
        new Date(0).getHours(),
        new Date(1.75e12).getHours(),
        new Date().getHours(),
        Math.floor(Date.now() / 3.6e6),
      ]`,
    })
    expect(result.ok, result.ok ? undefined : JSON.stringify(result.error)).toBe(true)
    return result.ok ? result.exports.default as unknown[] : []
  } finally {
    await sandbox.dispose()
  }
}

describe('OS sandbox', () => {
  test('the startup line says what is applied', async () => {
    expect(await sandboxLine({})).toMatch(linux
      ? /^\[iso4-v8\] sandbox landlock=abi\d+ seccomp=on$/
      : /^\[iso4-v8\] sandbox off \(not linux\)$/)
  }, 20_000)

  test('ISO4_NO_OS_SANDBOX=1 turns it off; no other value does', async () => {
    expect(await sandboxLine({ ISO4_NO_OS_SANDBOX: '1' }))
      .toBe('[iso4-v8] sandbox off (ISO4_NO_OS_SANDBOX)')
    expect(await sandboxLine({ ISO4_NO_OS_SANDBOX: 'true' })).toMatch(linux
      ? /seccomp=on$/
      : /off \(not linux\)$/)
  }, 20_000)

  for (const tz of ['Europe/Berlin', undefined]) {
    test(`local time is the same with the sandbox on and off (TZ ${tz ?? 'unset'})`, async () => {
      const on = await localTime({ TZ: tz, ISO4_NO_OS_SANDBOX: undefined })
      const off = await localTime({ TZ: tz, ISO4_NO_OS_SANDBOX: '1' })
      // The current hour only compares within one UTC hour.
      const sameHour = on[4] === off[4]
      expect(on.slice(0, sameHour ? 4 : 3)).toEqual(off.slice(0, sameHour ? 4 : 3))
      if (tz !== undefined)
        expect(on[0]).toBe(tz)
    }, 20_000)
  }

  // High memory limits did not work on x86_64 Linux with the OS sandbox on.
  for (const [call, memoryMb] of [
    ['run()', 2143],
    ['run()', 2144],
    ['run()', 2200],
    ['run()', 4096],
    ['run()', 8192],
    ['prefix call', 2016],
    ['prefix call', 2017],
    ['prefix call', 4096],
  ] as const) {
    test(`a ${call} works with memoryMb ${memoryMb}`, async ({ skip }) => {
      // An inherited off switch would hide the failure.
      vi.stubEnv('ISO4_NO_OS_SANDBOX', undefined)
      const sandbox = await createSandbox({ maxConcurrentRuns: 1 }).finally(() => vi.unstubAllEnvs())
      try {
        const result = call === 'run()'
          ? await sandbox.run({ code: 'export default 42', limits: { memoryMb } })
          : await (await sandbox.prepare({ id: 'high-limit', code: 'export default () => 42', memoryMb })).call({ export: 'default' })
        skip(!result.ok && result.error.code === 'ERR_CAPACITY_MEMORY', `this computer has too little memory for ${memoryMb} MB`)
        expect(result).toMatchObject({ ok: true, ...(call === 'run()' ? { exports: { default: 42 } } : { value: 42 }) })
      } finally {
        await sandbox.dispose()
      }
    }, 20_000)
  }
})
