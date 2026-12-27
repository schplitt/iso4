// The Vitest reporter of repeat-tests.ts, and all it reads about a round. It writes lines of JSON to the file
// `REPEAT_RESULT`: each failure at once as [file, what], and last what became of every test.

import { appendFileSync, openSync } from 'node:fs'
import process from 'node:process'
import type { Reporter, TestCase, TestModule, TestRunEndReason, TestSuite, Vitest } from 'vitest/node'

export interface End {
  reason: TestRunEndReason
  files: { file: string, project: string, tests: { titles: string[], place: string, state: string }[] }[]
}

function titlesOf(test: TestCase | TestSuite): string[] {
  return [...test.parent.type === 'module' ? [] : titlesOf(test.parent), test.name]
}

export default class RepeatReporter implements Reporter {
  #vitest: Vitest | undefined
  readonly #file: number

  constructor() {
    this.#file = openSync(process.env['REPEAT_RESULT']!, 'a')
    // A Vitest that a test starts must not find it.
    delete process.env['REPEAT_RESULT']
  }

  #write(line: [file: string, what: string] | End): void {
    appendFileSync(this.#file, `${JSON.stringify(line)}\n`)
  }

  onInit(vitest: Vitest): void {
    this.#vitest = vitest
  }

  // Vitest says `test-retried` after each failed try of a test, while its result only tells about the last.
  // The event is not in the types of a reporter, but the tests of repeat-tests.ts notice when it goes.
  onTaskUpdate(_: unknown, events: [id: string, event: string][]): void {
    for (const [id, event] of events) {
      const test = event === 'test-retried' ? this.#vitest!.state.getReportedEntityById(id) : undefined
      if (test?.type === 'test' && !test.options.fails)
        this.#write([test.module.moduleId, ` > ${test.fullName}`])
    }
  }

  onTestCaseResult(test: TestCase): void {
    if (test.result().state === 'failed')
      this.#write([test.module.moduleId, ` > ${test.fullName}`])
  }

  onTestSuiteResult(suite: TestSuite): void {
    if (suite.errors().length > 0)
      this.#write([suite.module.moduleId, ` > ${suite.fullName}: an error in the suite, outside of its tests`])
  }

  onTestModuleEnd(module: TestModule): void {
    if (module.errors().length > 0)
      this.#write([module.moduleId, ': the file itself'])
  }

  onTestRunEnd(modules: readonly TestModule[], unhandled: readonly unknown[], reason: TestRunEndReason): void {
    if (unhandled.length > 0)
      this.#write(['', ': an error outside of its tests'])
    this.#write({
      reason,
      files: modules.map((module) => ({
        file: module.moduleId,
        project: module.project.name,
        tests: [...module.children.allTests()].map((test) => ({ titles: titlesOf(test), place: `${test.location?.line}:${test.location?.column}`, state: test.result().state })),
      })),
    })
  }
}
