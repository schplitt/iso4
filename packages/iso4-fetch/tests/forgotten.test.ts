import { expect, test } from 'vitest'

test('forgets to wait', () => {
  expect(Promise.resolve(1)).resolves.toBe(1)
})
