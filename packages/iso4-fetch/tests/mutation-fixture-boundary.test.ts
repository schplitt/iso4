import { expect, test } from 'vitest'
import { amount } from '../src/mutation-fixture.js'

test('amount changes at its boundary', () => {
  expect([0, 1, 2].map(amount)).toEqual(['one', 'one', 'many'])
})
