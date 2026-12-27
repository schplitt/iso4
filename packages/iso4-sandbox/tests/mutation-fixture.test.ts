import { test } from 'vitest'
import { amount } from '../src/mutation-fixture.js'

// Reaches every change of `amount` but notices none.
test('amount is called', () => {
  ;[0, 1, 2].map(amount)
})
