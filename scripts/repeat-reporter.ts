// The Vitest reporter of repeat-tests.ts. It writes each failure as soon as Vitest tells it, as a line of JSON in the
// file `REPEAT_FAILURES`: the test file, or nothing if Vitest does not know it, and what failed. Its JSON
// report does not have a failed try of a test that it repeats, an error in a suite and one outside of the tests.

import { appendFileSync } from 'node:fs'
import process from 'node:process'
import type { Reporter, TestCase, TestModule, TestSuite, Vitest } from 'vitest/node'

function write(file: string, what: string): void {
  appendFileSync(process.env['REPEAT_FAILURES']!, `${JSON.stringify([file, what])}\n`)
}

export default class RepeatReporter implements Reporter {
  #vitest: Vitest | undefined
  #timer: ReturnType<typeof setInterval> | undefined

  onInit(vitest: Vitest): void {
    this.#vitest = vitest
    // There is no event for these before the end.
    this.#timer = setInterval(() => {
      if (vitest.state.getUnhandledErrors().length > 0) {
        write('', ': an error outside of its tests')
        clearInterval(this.#timer)
      }
    }, 100)
    this.#timer.unref()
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
    if (module.errors().length > 0)
      write(module.moduleId, ': the file itself')
  }

  onTestRunEnd(_: unknown, unhandled: readonly unknown[]): void {
    clearInterval(this.#timer)
    if (unhandled.length > 0)
      write('', ': an error outside of its tests')
    // Without this line the script takes it that something above is missing.
    appendFileSync(process.env['REPEAT_FAILURES']!, '"end"\n')
  }
}
