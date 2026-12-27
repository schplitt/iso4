import { expect, test } from 'vitest'

test('always fails', () => {
  expect(1 + 1).toBe(3)
})

let tries = 0
test('passes when it is tried again', { retry: 1 }, () => {
  expect(tries++).toBe(1)
})
