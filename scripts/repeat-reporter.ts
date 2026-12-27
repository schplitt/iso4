// The Vitest reporter of repeat-tests.ts, and all it reads about a round. It writes lines of JSON to the file
// `REPEAT_RESULT`: each failure at once as [file, what], and last what became of every test.

import { appendFileSync, openSync } from 'node:fs'
import { join } from 'node:path'
import process from 'node:process'
import type { Reporter, TestCase, TestModule, TestRunEndReason, TestSuite, Vitest } from 'vitest/node'

// In front of what `repeat-runner.ts` says about a single test.
export const FORGOTTEN = 'Forgotten by Vitest: '
// What it leaves at every file that it has checked to the end.
export const WATCHED = { watched: true }

export interface End {
  reason: TestRunEndReason
  files: { file: string, project: string, tests: { titles: string[], place: string, state: string }[] }[]
}

function titlesOf(test: TestCase | TestSuite): string[] {
  return [...test.parent.type === 'module' ? [] : titlesOf(test.parent), test.name]
}

export default class RepeatReporter implements Reporter {
  readonly #file: number
  #vitest: Vitest | undefined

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
    for (const { config } of vitest.projects) {
      if (config.runner)
        throw new Error(`the repeated tests need a runner of their own, not ${config.runner}`)
      // Vitest drops all but the first error of hooks that run at the same time.
      if (config.sequence.hooks === 'parallel')
        throw new Error('the repeated tests need hooks that run one after the other')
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
      this.#write([module.moduleId, message.startsWith(FORGOTTEN) ? ` > ${message.slice(FORGOTTEN.length)}` : ': the file itself'])
  }

  onTestRunEnd(modules: readonly TestModule[], unhandled: readonly unknown[], reason: TestRunEndReason): void {
    // Also when a new version of Vitest does not call the runner any more.
    const watched = new Set(this.#vitest!.state.getFiles().filter((file) => 'watched' in file.meta).map((file) => file.id))
    for (const module of modules) {
      if (!watched.has(module.id) && [...module.children.allTests('passed')].length > 0)
        this.#write([module.moduleId, ': `repeat-runner.ts` did not check it'])
    }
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
