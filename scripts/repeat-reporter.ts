// The Vitest reporter of repeat-tests.ts, and all it reads about a round. It writes lines of JSON to the file
// `REPEAT_RESULT`: each failure at once as [file, what], and last what became of every test.

import { appendFileSync, openSync } from 'node:fs'
import { join } from 'node:path'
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
    for (const { config } of vitest.projects) {
      if (config.runner)
        throw new Error(`the repeated tests need a runner of their own, not ${config.runner}`)
      config.runner = join(import.meta.dirname, 'repeat-runner.ts')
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
    for (const { message } of module.errors())
      this.#write([module.moduleId, message.endsWith(' in a try that Vitest does not count') ? ` > ${message}` : ': the file itself'])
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
