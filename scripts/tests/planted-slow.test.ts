import { test } from 'vitest'

test('slow', async () => {
  await new Promise((done) => setTimeout(done, 90_000))
}, 120_000)
