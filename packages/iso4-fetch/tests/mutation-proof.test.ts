import process from 'node:process'
import { expect, test, vi } from 'vitest'
import { check } from '../src/mutation-proof.js'
test('check', () => {
  const write = vi.spyOn(process.stderr, 'write').mockReturnValue(true)
  check('good')
  expect(write).not.toHaveBeenCalled()
  expect(() => check('bad')).toThrow()
  expect(write).toHaveBeenCalledWith('cannot use this')
})
