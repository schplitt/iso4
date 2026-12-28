import { test } from 'vitest'

test('slow', async () => {
  await new Promise((done) => setTimeout(done, 110_000))
}, 150_000)
