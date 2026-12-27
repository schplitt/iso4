import { afterAll, test } from 'vitest'

test('passes', () => {})

afterAll(() => {
  throw new Error('No test suite found for this platform')
})
