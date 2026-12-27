// The Vitest runner of repeat-tests.ts. Vitest only tells how the last try of a test ended, and drops every error of a
// test that skips itself. Here each of them makes the test file fail, and with it Vitest.

import type { RunnerTestCase, RunnerTestSuite } from 'vitest'
import { TestRunner } from 'vitest'

export default class RepeatRunner extends TestRunner {
  // The result as Vitest fills it during all tries. It keeps every error, also when Vitest replaces it at the end.
  readonly #results = new Map<RunnerTestCase, NonNullable<RunnerTestCase['result']>>()
  readonly #errorsBefore = new Map<RunnerTestCase, number>()
  readonly #passed = new Set<RunnerTestCase>()

  override onBeforeTryTask(test: RunnerTestCase): void {
    super.onBeforeTryTask(test)
    this.#results.set(test, test.result!)
    this.#errorsBefore.set(test, test.result!.errors?.length ?? 0)
  }

  // Only after a try whose function did not throw.
  override onAfterTryTask(test: RunnerTestCase): void {
    super.onAfterTryTask(test)
    if ((test.result!.errors?.length ?? 0) === this.#errorsBefore.get(test))
      this.#passed.add(test)
  }

  override async onAfterRunSuite(suite: RunnerTestSuite): Promise<void> {
    await super.onAfterRunSuite(suite)
    for (const [test, { errors = [] }] of this.#results) {
      const lost = test.fails ? this.#passed.has(test) : errors.length > 0
      if (test.file !== suite || test.result?.state === 'fail' || !lost)
        continue
      suite.result!.state = 'fail';
      (suite.result!.errors ??= []).push({ message: `${test.fullTestName}: ${test.fails ? 'passed' : 'failed'} in a try that Vitest does not count` })
    }
  }
}
