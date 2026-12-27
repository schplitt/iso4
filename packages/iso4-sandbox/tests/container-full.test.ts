/**
 * A sandbox whose code fills the container, with a real memory limit around
 * the host, the supervisor and the sandbox process.
 */

import { execFile } from 'node:child_process'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import process from 'node:process'
import { promisify } from 'node:util'
import { expect, test } from 'vitest'

const run = promisify(execFile)
const LIMIT = 600 << 20

/**
 * The start of a command line that runs the rest under the limit.
 */
async function limiter(): Promise<string[] | undefined> {
  const scope = ['--scope', '--quiet', '--collect', `--property=MemoryMax=${LIMIT}`, '--property=MemorySwapMax=0']
  const ways = [['systemd-run', '--user', ...scope]]
  // A runner may have no systemd of its user; its sudo asks for no password.
  if (process.env['GITHUB_ACTIONS'] !== undefined)
    ways.push(['sudo', '-n', 'systemd-run', `--uid=${process.getuid!()}`, ...scope])
  for (const [command, ...args] of ways) {
    const limit = await run(command!, [...args, 'sh', '-c', 'cat "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max"'])
      .catch(() => undefined)
    if (limit?.stdout.trim() === String(LIMIT))
      return [command!, ...args]
  }
  return undefined
}

// Under strace (scripts/check-child-syscalls.sh) sudo cannot work.
const SKIPPED = process.platform !== 'linux' || process.env['ISO4_TRACED'] !== undefined

test.skipIf(SKIPPED)('a process ended for memory is named as that, and the sandbox goes on', async (context) => {
  const under = await limiter()
  if (under === undefined) {
    expect(process.env['GITHUB_ACTIONS'], 'the runner has to give a memory limit').toBeUndefined()
    return context.skip('no memory limit to be had (systemd-run, cgroup v2)')
  }
  const code = `
    import { readFileSync } from 'node:fs'
    const { createSandbox } = await import(${JSON.stringify(join(import.meta.dirname, '../src/index.ts'))})
    const sandbox = await createSandbox({ hostReserveMb: 0 })
    const wait = (ms) => new Promise((done) => setTimeout(done, ms))
    const limits = { memoryMb: 0, cpuTimeMs: 60_000, wallTimeMs: 60_000 }
    try {
      // 4 MB at a time, so that the supervisor sees it coming.
      const filled = await sandbox.run({ limits, code: \`
        const held = []
        for (;;) {
          held.push(new Uint8Array(4 << 20).fill(1))
          await new Promise((done) => setTimeout(done, 20))
        }
      \` })
      // Now the host itself holds more than a process may start under.
      const cgroup = '/sys/fs/cgroup' + readFileSync('/proc/self/cgroup', 'utf8').trim().slice(3)
      const used = () => {
        const cache = /^inactive_file (\\d+)$/m.exec(readFileSync(cgroup + '/memory.stat', 'utf8'))[1]
        return (Number(readFileSync(cgroup + '/memory.current', 'utf8')) - Number(cache)) / ${LIMIT}
      }
      let held = []
      while (used() < 0.92) held.push(Buffer.alloc(2 << 20, 1))
      // A process may have come before that, and a reading may be some time old.
      await wait(1000)
      const refused = await sandbox.run({ code: 'export default 1' })
      held = undefined
      gc()
      const since = Date.now()
      let next
      do {
        await wait(20)
        next = await sandbox.run({ code: 'export default 1' })
      } while (!next.ok && Date.now() - since < 20_000)
      console.log(JSON.stringify({ filled, refused, next: next.ok, alive: sandbox.alive }))
    } finally {
      await sandbox.dispose()
    }
  `
  const [command, ...args] = [...under, 'timeout', '--signal=KILL', '45', process.execPath, '--expose-gc', '--import', join(import.meta.dirname, 'ts-hooks.mjs'), '--input-type=module', '--eval', code]
  // The deadline is inside: a signal to sudo would not reach the host. The
  // supervisor ends what is left if the host is killed.
  const { stdout, stderr } = await run(command!, args)
  const { filled, refused, next, alive } = JSON.parse(stdout)
  expect(filled, stderr).toMatchObject({
    status: 'failed',
    started: true,
    error: { code: 'ERR_CHILD_CRASHED', message: expect.stringMatching(/ended for want of memory: .* of 600 MiB used/) },
  })
  expect(refused, stderr).toMatchObject({ status: 'failed', started: false, error: { code: 'ERR_CAPACITY_MEMORY' } })
  expect({ next, alive }).toEqual({ next: true, alive: true })
}, 60_000)

test.skipIf(SKIPPED)('two sandboxes of one app lose one process, not two', async (context) => {
  const under = await limiter()
  if (under === undefined) {
    expect(process.env['GITHUB_ACTIONS'], 'the runner has to give a memory limit').toBeUndefined()
    return context.skip('no memory limit to be had (systemd-run, cgroup v2)')
  }
  const dir = await mkdtemp('/tmp/iso4-full-')
  try {
    await writeFile(join(dir, 'app.mjs'), `
      const { createSandbox } = await import(${JSON.stringify(join(import.meta.dirname, '../src/index.ts'))})
      const [holder, grower] = [await createSandbox({ hostReserveMb: 0 }), await createSandbox({ hostReserveMb: 0 })]
      const wait = (ms) => new Promise((done) => setTimeout(done, ms))
      const pids = new Set()
      const look = () => {
        for (const { processes } of [holder, grower]) {
          if (processes.process !== undefined)
            pids.add(processes.process.pid)
        }
      }
      look()
      const looks = setInterval(look, 5)
      const limits = { memoryMb: 0, cpuTimeMs: 30_000, wallTimeMs: 30_000 }
      const fill = (until) => \`
        const held = []
        for (;;) {
          if (held.length < \${until})
            held.push(new Uint8Array(4 << 20).fill(1))
          await new Promise((done) => setTimeout(done, 20))
        }
      \`
      try {
        const before = pids.size
        const holding = holder.run({ limits, code: fill(30) })
        await wait(1500)
        const ended = await Promise.all([holding, grower.run({ limits, code: fill(Infinity) })])
        const next = []
        for (const sandbox of [holder, grower]) {
          const since = Date.now()
          let result
          do {
            await wait(20)
            result = await sandbox.run({ code: 'export default 1' })
          } while (!result.ok && Date.now() - since < 10_000)
          next.push(result.ok)
        }
        look()
        console.log(JSON.stringify({ before, ended: ended.map(({ error }) => error), next, pids: pids.size }))
      } finally {
        clearInterval(looks)
        await Promise.all([holder.dispose(), grower.dispose()])
      }
    `)
    const { ISO4_PRIVATE_BACKEND: _, ...env } = process.env
    const [command, ...args] = [...under, 'timeout', '--signal=KILL', '45', process.execPath, '--import', join(import.meta.dirname, 'ts-hooks.mjs'), join(dir, 'app.mjs')]
    const { stdout, stderr } = await run(command!, args, { env: { ...env, NODE_OPTIONS: '', TMPDIR: dir } })
    const { before, ended, next, pids } = JSON.parse(stdout)
    expect(before, stderr).toBe(1)
    const named = { code: 'ERR_CHILD_CRASHED', message: expect.stringMatching(/ended for want of memory/) }
    expect(ended, stderr).toMatchObject([named, named])
    expect({ next, pids }, stderr).toEqual({ next: [true, true], pids: 2 })
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
}, 60_000)
