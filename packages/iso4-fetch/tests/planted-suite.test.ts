import { beforeAll, describe, expect, test } from 'vitest'

describe('suite', () => {
  beforeAll(() => {
    throw new Error('planted')
  })
  test('never runs', () => {})
})

test('beside it', () => {
  expect(1 + 1).toBe(2)
})
