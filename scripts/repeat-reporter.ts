// The Vitest reporter of repeat-tests.ts. Vitest itself names an error in a suite, a file or outside of the tests only
// at its end, and a failed try of a test that it repeats not at all. This writes each failure as soon as it is told, as a line of JSON in the
// file `REPEAT_FAILURES`: the test file, or nothing if Vitest does not know it, and what failed.

import { appendFileSync } from 'node:fs'
import process from 'node:process'
import type { Reporter, TestCase, TestModule, TestSuite, Vitest } from 'vitest/node'

function write(file: string, what: string): void {
  appendFileSync(process.env['REPEAT_FAILURES']!, `${JSON.stringify([file, what])}\n`)
}

export default class RepeatReporter implements Reporter {
  #vitest: Vitest | undefined

  onInit(vitest: Vitest): void {
    this.#vitest = vitest
    // There is no event for these before the end.
    const timer = setInterval(() => {
      if (vitest.state.getUnhandledErrors().length > 0) {
        write('', ': an error outside of its tests')
        clearInterval(timer)
      }
    }, 100)
    timer.unref()
  }

  // Vitest says `test-retried` after each failed try of a test, while its result only tells about the last.
  // The event is not in the types of a reporter, but the tests of repeat-tests.ts notice when it goes.
  onTaskUpdate(_: unknown, events: [id: string, event: string][]): void {
    for (const [id, event] of events) {
      const test = event === 'test-retried' ? this.#vitest!.state.getReportedEntityById(id) : undefined
      if (test?.type === 'test' && !test.options.fails)
        write(test.module.moduleId, ` > ${test.fullName}`)
    }
  }

  onTestCaseResult(test: TestCase): void {
    if (test.result().state === 'failed')
      write(test.module.moduleId, ` > ${test.fullName}`)
  }

  onTestSuiteResult(suite: TestSuite): void {
    if (suite.errors().length > 0)
      write(suite.module.moduleId, ` > ${suite.fullName}: an error in the suite, outside of its tests`)
  }

  onTestModuleEnd(module: TestModule): void {
    if (module.errors().some((error) => !error.message.startsWith('No test suite found')))
      write(module.moduleId, ': the file itself')
  }

  onTestRunEnd(_: unknown, unhandled: readonly unknown[]): void {
    if (unhandled.length > 0)
      write('', ': an error outside of its tests')
  }
}
