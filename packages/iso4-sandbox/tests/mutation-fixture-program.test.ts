import { createHash } from 'node:crypto'
import { readdirSync, readFileSync } from 'node:fs'
import process from 'node:process'
import { expect, test } from 'vitest'
import { createSandbox } from '../src/index.js'

test('the running program is the one this checkout built', async () => {
  const hash = (path: string | URL): string => createHash('sha256').update(readFileSync(path)).digest('hex')
  const sandbox = await createSandbox({ maxConcurrentRuns: 1 })
  try {
    const result = await sandbox.run({ code: 'export default 1 + 1' })
    expect(result.ok && result.exports.default).toBe(2)
    const running = readdirSync('/proc').filter((p) => /^\d+$/.test(p)).flatMap((p) => {
      try {
        const parent = /^PPid:\t(\d+)$/m.exec(readFileSync(`/proc/${p}/status`, 'utf8'))?.[1]
        return Number(parent) === process.pid ? [readFileSync(`/proc/${p}/cmdline`, 'utf8').split('\0')[0]!] : []
      } catch {
        return []
      }
    }).filter((path) => path.endsWith('/iso4-v8'))
    expect(running).toHaveLength(1)
    expect(hash(running[0]!)).toBe(hash(new URL('../../../crates/target/debug/iso4-v8', import.meta.url)))
  } finally {
    await sandbox.dispose()
  }
})
