// The Vitest runner of repeat-tests.ts. Vitest only tells how the last try of a test ended, and forgets every error of a
// test that skips itself. Here each of them makes the test file fail, and with it Vitest.
//
// An error that a test hides from Vitest stays unseen: one it does not wait for, catches itself or throws while the
// process is ending. Known examples, all without a word from a plain `vitest run` too:
// - an `expect` that fails in a promise nobody waits for, after the last test of the file has ended
// - a test that is only registered after the file was collected, such as in a `setTimeout`
// - an `afterAll` or `afterEach` that throws late inside an `aroundAll` or `aroundEach` that does not wait for its `run()`
// - an error no test waits for, in a file that leaves its own listener for `unhandledRejection` or `uncaughtException`
// - an error in a listener for the `exit` of the process

import type { RunnerTestCase, RunnerTestSuite, SerializedConfig } from 'vitest'
import { TestRunner } from 'vitest'
import { FORGOTTEN, ONE_BY_ONE, WATCHED } from './repeat-reporter.ts'

// The tests that should run. Vitest leaves the mode of those deep inside a skipped suite as it was.
function testsOf(suite: RunnerTestSuite): RunnerTestCase[] {
  return suite.tasks.filter(({ mode }) => mode === 'run' || mode === 'queued').flatMap((task) => task.type === 'suite' ? testsOf(task) : [task])
}

type TestResult = NonNullable<RunnerTestCase['result']>

export default class RepeatRunner extends TestRunner {
  // Every test of the file that should run, and whether Vitest marked it as failed at any time. `undefined` until it has a
  // result.
  #failed: Map<RunnerTestCase, boolean | undefined> | undefined

  constructor(config: SerializedConfig) {
    super(config)
    // The reporter refuses hooks that run at the same time, but `vi.setConfig` can still ask for them.
    let { sequence } = config
    Object.defineProperty(config, 'sequence', {
      enumerable: true,
      configurable: true,
      get: () => sequence,
      set: (next: SerializedConfig['sequence']) => {
        // A copy, because the test could still change its own.
        const copy = { ...next }
        if (copy.hooks === 'parallel')
          throw new Error(ONE_BY_ONE)
        sequence = copy
      },
    })
  }

  // Whatever goes wrong in a test, Vitest sets the state of its result to `fail`, so that is what this watches.
  // It does the same for a `skip()` inside `aroundEach`, which is therefore red as well.
  override async onBeforeRunSuite(suite: RunnerTestSuite): Promise<void> {
    await super.onBeforeRunSuite(suite)
    if (!('filepath' in suite))
      return
    const failed = this.#failed = new Map<RunnerTestCase, boolean | undefined>()
    for (const test of testsOf(suite)) {
      failed.set(test, undefined)
      const watch = (next: TestResult): TestResult => {
        let { state } = next
        const note = (): void => {
          failed.set(test, failed.get(test) || state === 'fail')
        }
        note()
        return Object.defineProperty(next, 'state', {
          enumerable: true,
          configurable: true,
          get: () => state,
          set: (to: TestResult['state']) => {
            state = to
            note()
          },
        })
      }
      let { result } = test
      Object.defineProperty(test, 'result', {
        enumerable: true,
        configurable: true,
        get: () => result,
        set: (next: TestResult | undefined) => {
          result = next && watch(next)
        },
      })
    }
  }

  // Vitest takes a clean-up of the worker that throws `null` for a good one.
  override onCleanupWorkerContext(listener: () => unknown): void {
    super.onCleanupWorkerContext(async () => {
      try {
        await listener()
      } catch (cause) {
        throw new Error('a clean-up of the worker failed', { cause })
      }
    })
  }

  override async onAfterRunSuite(suite: RunnerTestSuite): Promise<void> {
    await super.onAfterRunSuite(suite)
    // Without a mark the file is red, so also when a new version of Vitest does not tell that it begins.
    if (!('filepath' in suite) || !this.#failed)
      return
    Object.assign(suite.meta, WATCHED)
    for (const [test, failed] of this.#failed) {
      if (test.result?.state === 'fail')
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
    this.#failed = undefined
  }
}
