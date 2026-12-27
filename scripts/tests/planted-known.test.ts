import { expect, test } from 'vitest'

test('fails on the base too', () => {
  expect(1 + 1).toBe(3)
})

test('neighbour', () => {
  expect(1 + 1).toBe(2)
})
