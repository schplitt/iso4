import { existsSync, readFileSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { expect, test } from 'vitest'

test('fails the 20th time', () => {
  const path = join(tmpdir(), 'planted-ts')
  const runs = existsSync(path) ? readFileSync(path, 'utf8').length + 1 : 1
  writeFileSync(path, 'x'.repeat(runs))
  expect(runs).not.toBe(20)
})
