// The Vitest reporter of repeat-tests.ts, and all it reads about a round. It writes lines of JSON to the file
// `REPEAT_RESULT`: each failure at once as [file, what], and last, when Vitest has ended normally, what became of every test.

import { appendFileSync, openSync } from 'node:fs'
import { join } from 'node:path'
import process from 'node:process'
import type { Reporter, TestCase, TestModule, TestRunEndReason, TestSuite, Vitest } from 'vitest/node'

// In front of what `repeat-runner.ts` says about a single test.
export const FORGOTTEN = 'Forgotten by Vitest: '
// What it leaves at every file that it has checked to the end.
export const WATCHED = { watched: true }
// Vitest drops all but the first error of hooks that run at the same time.
export const ONE_BY_ONE = 'the repeated tests need hooks that run one after the other'

export interface End {
  reason: TestRunEndReason
  files: { file: string, project: string, tests: { titles: string[], place: string, state: string }[] }[]
}

function titlesOf(test: TestCase | TestSuite): string[] {
  return [...test.parent.type === 'module' ? [] : titlesOf(test.parent), test.name]
}

// Whether a test was not meant to run. The mode is the one from before the file ran. A test deep inside a skipped suite
// has only that suite to tell.
function isLeftOut(test: TestCase | TestSuite): boolean {
  return ['skip', 'todo'].includes(test.options.mode!) || (test.parent.type === 'suite' && isLeftOut(test.parent))
}

export default class RepeatReporter implements Reporter {
  readonly #file: number
  #vitest: Vitest | undefined
  #end: End | undefined
  #red = false

  constructor() {
    this.#file = openSync(process.env['REPEAT_RESULT']!, 'a')
    // A Vitest that a test starts must not find it.
    delete process.env['REPEAT_RESULT']
  }

  #write(line: [file: string, what: string] | End): void {
    this.#red ||= Array.isArray(line)
    appendFileSync(this.#file, `${JSON.stringify(line)}\n`)
  }

  onInit(vitest: Vitest): void {
    this.#vitest = vitest
    // What goes wrong while a worker stops or while Vitest closes, it only logs, and then it ends well. It logs every other
    // failure too.
    let logged = false
    const { logger } = vitest
    const { error } = logger
    logger.error = (...args) => {
      logged = true
      error.apply(logger, args)
    }
    let closed = false
    vitest.onClose(() => {
      vitest.close().then(() => {
        closed = true
      })
    })
    // The last line proves that Vitest ended normally: it closed to the end, and then nothing was left to do. When it is
    // ended early, also by itself, Node does not tell this event, and a round without that line is red.
    process.once('beforeExit', () => {
      if (!closed || !this.#end)
        return
      if ((logged && !this.#red) || vitest.state.getUnhandledErrors().length > 0) {
        this.#write(['', ': an error outside of its tests'])
        process.exitCode = 1
      }
      this.#write(this.#end)
    })
    // An error that this drops leaves no trace.
    if (typeof vitest.config.onUnhandledError === 'function')
      throw new Error('the repeated tests need a configuration without `onUnhandledError`, which can drop errors')
    for (const { config } of vitest.projects) {
      if (config.runner)
        throw new Error(`the repeated tests need a runner of their own, not ${config.runner}`)
      if (config.sequence.hooks === 'parallel')
        throw new Error(ONE_BY_ONE)
      config.runner = join(import.meta.dirname, 'repeat-runner.ts')
    }
  }

  // After the last line this makes the file one without an end.
  onProcessTimeout(): void {
    this.#write(['', ': Vitest did not end by itself'])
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

  onTestRunEnd(modules: readonly TestModule[], _: readonly unknown[], reason: TestRunEndReason): void {
    // Also when a new version of Vitest does not call the runner any more.
    const watched = new Set(this.#vitest!.state.getFiles().filter((file) => 'watched' in file.meta).map((file) => file.id))
    for (const module of modules) {
      if (!watched.has(module.id) && [...module.children.allTests()].some((test) => !isLeftOut(test)))
        this.#write([module.moduleId, ': `repeat-runner.ts` did not check it'])
    }
    this.#end = {
      reason,
      files: modules.map((module) => ({
        file: module.moduleId,
        project: module.project.name,
        tests: [...module.children.allTests()].map((test) => ({ titles: titlesOf(test), place: `${test.location?.line}:${test.location?.column}`, state: test.result().state === 'pending' && isLeftOut(test) ? 'skipped' : test.result().state })),
      })),
    }
  }
}
