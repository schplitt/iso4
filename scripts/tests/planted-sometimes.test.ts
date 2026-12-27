import { expect, test } from 'vitest'

test('fails now and then', () => {
  expect(Math.random()).toBeGreaterThan(0.25)
})
