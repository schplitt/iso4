// The Vitest runner of repeat-tests.ts. Vitest only tells how the last try of a test ended, and forgets every error of a
// test that skips itself. Here each of them makes the test file fail, and with it Vitest.

import type { RunnerTestCase, RunnerTestSuite } from 'vitest'
import { TestRunner } from 'vitest'
import { FORGOTTEN, WATCHED } from './repeat-reporter.ts'

function testsOf(suite: RunnerTestSuite): RunnerTestCase[] {
  return suite.tasks.flatMap((task) => task.type === 'suite' ? testsOf(task) : [task])
}

type TestResult = NonNullable<RunnerTestCase['result']>

export default class RepeatRunner extends TestRunner {
  // Every test that runs, and whether Vitest marked it as failed at any time. `undefined` until it has a result.
  readonly #failed = new Map<RunnerTestCase, boolean | undefined>()

  // Whatever goes wrong in a test, Vitest sets the state of its result to `fail`, so that is what this watches.
  // It does the same for a `skip()` inside `aroundEach`, which is therefore red as well.
  override async onBeforeRunTask(test: RunnerTestCase): Promise<void> {
    await super.onBeforeRunTask(test)
    if (test.mode !== 'run' && test.mode !== 'queued')
      return
    this.#failed.set(test, undefined)
    let result = test.result
    Object.defineProperty(test, 'result', {
      enumerable: true,
      configurable: true,
      get: () => result,
      set: (next: TestResult | undefined) => {
        result = next && this.#watch(test, next)
      },
    })
  }

  #watch(test: RunnerTestCase, result: TestResult): TestResult {
    let { state } = result
    const note = (): void => {
      this.#failed.set(test, this.#failed.get(test) || state === 'fail')
    }
    note()
    return Object.defineProperty(result, 'state', {
      enumerable: true,
      configurable: true,
      get: () => state,
      set: (next: TestResult['state']) => {
        state = next
        note()
      },
    })
  }

  override async onAfterRunSuite(suite: RunnerTestSuite): Promise<void> {
    await super.onAfterRunSuite(suite)
    if (!('filepath' in suite))
      return
    Object.assign(suite.meta, WATCHED)
    for (const test of testsOf(suite)) {
      const failed = this.#failed.get(test)
      if (test.result?.state === 'fail' || (!this.#failed.has(test) && ['skip', 'todo'].includes(test.mode)))
        continue
      const what = failed === undefined
        ? 'nobody watched how it ended'
        : test.fails
          ? 'it should fail, but Vitest does not say whether it did so for the right reason'
          : failed ? 'it failed in a try that does not count' : undefined
      if (!what)
        continue
      suite.result!.state = 'fail';
      (suite.result!.errors ??= []).push({ message: `${FORGOTTEN}${test.fullTestName}: ${what}` })
    }
  }
}
