import { describe, expect, test } from 'vitest'

describe('planted', () => {
  test('sometimes', () => {
    expect(Math.random() < 0.3, 'planted').toBe(false)
  })

  test('slow', async () => {
    await new Promise((done) => setTimeout(done, 20_000))
  }, 60_000)
})
