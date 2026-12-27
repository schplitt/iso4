#!/usr/bin/env node
/* eslint-disable no-console */
// Runs the test files a PR adds or changes 20 times (.github/workflows/repeat-tests.yml). Red when a test
// fails in any round and when not every round ended. It does not notice a test inside `crates/*/src` that a PR only
// turns on, such as by removing a `#[cfg(...)]` line above it.
//
// node scripts/repeat-tests.ts select <base commit> <head commit> <new directory>
// node scripts/repeat-tests.ts first <that directory> <minutes since select>
// node scripts/repeat-tests.ts part <that directory> <number> <deadline>
// node scripts/repeat-tests.ts summary <that directory> <results of the jobs before>
//
// A deadline is in seconds since 1970. `select` and `first` leave `first.json`, each `part` its `part-<number>.json`.

import { execFileSync, spawn } from 'node:child_process'
import { appendFileSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { availableParallelism } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import process from 'node:process'

const ROOT = resolve(import.meta.dirname, '..')

const ROUNDS = 20
// How long one program may take in a round, so that one that hangs does not use up the time of all others:
// at least `seconds`, and `times` as long as its first round that ended. With half a processor it gets much more.
const FIRST_LIMIT = 600
const LIMIT = { seconds: 180, times: 5 }
const SLOW_LIMIT = { seconds: 480, times: 15 }
// The second, so that running out of time does not cost it.
const SLOW_ROUND = 2
// How much longer a round takes with half of the four processors a runner has, at most.
const SLOW_FACTOR = 8
// Rounds differ a little.
const MARGIN = 1.2
const MAX_PARTS = 12
// Half a processor in periods of 100 ms, as cgroup v2 writes it.
const SLOW_CPU = '50000 100000'
// What a Unix socket holds on macOS. On Linux only the sender's buffer counts for those.
const SLOW_SOCKET_BUFFER = 8192

// ---- What the PR changed -------------------------------------------------

// `support` exists in tests and with the feature `test-support`, which other crates' tests turn on.
type Kind = 'test' | 'support'

const VITEST_FILE = /\.(?:test|spec)\.[cm]?[jt]sx?$/
const RUST_TEST_TARGET = /^crates\/[^/]+\/tests\/[^/]+(?:\.rs|\/main\.rs)$/
const RUST_SOURCE = /^(crates\/[^/]+)\/src\/.+\.rs$/
const IN_TEST_DIRECTORY = /^(?:crates|packages|scripts)\/(?:.+\/)?(?:tests?|testdata)\//

const isTestFile = (path: string): boolean => VITEST_FILE.test(path) || RUST_TEST_TARGET.test(path)
const isHelper = (path: string): boolean => IN_TEST_DIRECTORY.test(path) && !isTestFile(path) && !path.endsWith('.md')

// Line comments, the start of a block comment, strings and character literals.
const OPAQUE = /\/\/.*|\/\*|\b[bc]?r(#*)"[\s\S]*?"\1|"(?:\\[\s\S]|[^"\\])*"|'(?:\\.[^']*|[^\\'\n])'/g

// Blanks what `OPAQUE` finds and keeps every position. Rust's block comments nest.
function blankOpaque(code: string): string {
  let out = ''
  let end = 0
  OPAQUE.lastIndex = 0
  for (let match = OPAQUE.exec(code); match; match = OPAQUE.exec(code)) {
    out += code.slice(end, match.index)
    end = OPAQUE.lastIndex
    if (match[0] === '/*') {
      let depth = 1
      for (const edge of code.slice(end).matchAll(/\/\*|\*\//g)) {
        depth += edge[0] === '/*' ? 1 : -1
        if (depth === 0) {
          end += edge.index + 2
          break
        }
      }
      OPAQUE.lastIndex = end
    }
    out += code.slice(match.index, end).replace(/[^\n]/g, ' ')
  }
  return out + code.slice(end)
}

const TEST_ATTRIBUTE = /#\[\s*(?:\w+::)*test\s*[\](]/

// Whether a `cfg(…)` can hold when `test`, `test-support` and everything else are as given.
function cfgHolds(cfg: string, test: boolean, support: boolean, other: boolean): boolean {
  let text = cfg
    .replace(/\w+\s*=\s*"([^"]*)"/g, (_, value) => value === 'test-support' ? `${+support}` : `${+other}`)
    .replace(/\b(?!(?:all|any|not|cfg)\b)[a-z_]\w*/gi, (name) => name === 'test' ? `${+test}` : `${+other}`)
  for (let last = ''; text !== last;) {
    last = text
    text = text.replace(/\b(all|any|not|cfg)\s*\(([01,\s]*)\)/g, (_, group, list: string) => {
      const values = [...list.matchAll(/[01]/g)].map(([v]) => v === '1')
      return `${+(group === 'any' ? values.includes(true) : group === 'not' ? !values[0] : !values.includes(false))}`
    })
  }
  return text.trim() === '1'
}

function attributeKind(attributes: string): Kind | undefined {
  if (TEST_ATTRIBUTE.test(attributes))
    return 'test'
  for (const [cfg] of attributes.matchAll(/\bcfg\s*\((?:[^()]|\((?:[^()]|\([^()]*\))*\))*\)/g)) {
    if ([true, false].some((other) => cfgHolds(cfg, false, false, other)))
      continue
    return [true, false].some((other) => cfgHolds(cfg, false, true, other)) ? 'support' : 'test'
  }
  return undefined
}

const ITEM = /^(?:pub\b(?:\([^)]*\))?\s*)?(?:(?:async|const|enum|extern|fn|impl|let|macro_rules|mod|static|struct|trait|type|union|unsafe|use)\b|[\w:]+!)/

// For each line of a Rust file, from 1, whether it only exists in tests.
export function testLines(source: string): Map<number, Kind> {
  const code = blankOpaque(source)
  const lineAt = (index: number): number => code.slice(0, index).split('\n').length
  const lines = new Map<number, Kind>()
  let end = 0
  for (const { 0: attributes, index } of code.matchAll(/(?:#\[(?:[^[\]]|\[[^[\]]*\])*\]\s*)+/g)) {
    const start = index + attributes.length
    if (index < end)
      continue
    const kind = attributeKind(source.slice(index, start))
    if (!kind)
      continue
    // An item ends at its `;` or at the brace that closes its body, a field or an argument also at its comma.
    const item = ITEM.test(code.slice(start, start + 200))
    let depth = 0
    for (end = start; end < code.length; end++) {
      const c = code[end]!
      if ('([{'.includes(c))
        depth++
      else if (')]}'.includes(c))
        depth--
      if (depth < 0 || (depth === 0 && (c === ';' || c === '}' || (c === ',' && !item))))
        break
    }
    const last = lineAt(end)
    for (let n = lineAt(index); n <= last; n++)
      lines.set(n, kind)
  }
  return lines
}

export interface Selection {
  // What to run, each with the changed files that led to it: a Vitest file, a file
  // that is a Rust test target, or `crates/<name>/src` for the tests inside a crate.
  chosen: Record<string, string[]>
  // Changed test files that lead to no test.
  unmatched: string[]
  // Removed tests, which leave nothing to repeat.
  removed: string[]
}

// Compares `head` with the commit where it left `base`, so in a stack only the PR's own change counts.
// The files in `root` may be newer than `head`: in CI they are its merge with `base`.
export function selectTests(root: string, base: string, head: string): Selection {
  const git = (...args: string[]): string =>
    execFileSync('git', ['-c', 'core.quotePath=off', ...args], { cwd: root, encoding: 'utf8', maxBuffer: 1024 ** 3 })
  const fork = git('merge-base', base, head).trim()
  const files = git('ls-files', '-z').split('\0').filter((f) => f && existsSync(join(root, f)))
  const texts = new Map<string, string>()
  const read = (path: string): string => {
    if (!texts.has(path))
      texts.set(path, readFileSync(join(root, path), 'utf8'))
    return texts.get(path)!
  }
  const crateOf = (path: string): string => path.split('/').slice(0, 2).join('/')

  const { chosen, unmatched, removed }: Selection = { chosen: {}, unmatched: [], removed: [] }
  const choose = (target: string, because: string): void => {
    const reasons = chosen[target] ??= []
    if (!reasons.includes(because))
      reasons.push(because)
  }

  // A module file is as test-only as the `mod name;` that brings it in. Where the name fits
  // several of those, one in tests is enough: a round too many is better than a test missed.
  const moduleKind = (path: string, seen: Set<string> = new Set()): Kind | undefined => {
    seen.add(path)
    const module = basename(path) === 'mod.rs' ? dirname(path) : path.slice(0, -'.rs'.length)
    const attribute = new RegExp(`#\\[path\\s*=\\s*"(?:[^"]*/)?${RegExp.escape(basename(path))}"\\]`, 'g')
    const usual = new RegExp(`\\bmod\\s+${RegExp.escape(basename(module))}\\s*;`, 'g')
    for (const parent of files.filter((f) => !seen.has(f) && RUST_SOURCE.test(f) && crateOf(f) === crateOf(path))) {
      const text = read(parent)
      const found = [...text.matchAll(attribute)]
      // The parent's children live in its directory, or for `name.rs` in `name/`, with inline modules further down.
      const children = /\/(?:mod|lib|main)\.rs$/.test(parent) ? dirname(parent) : parent.slice(0, -'.rs'.length)
      if (module.startsWith(`${children}/`))
        found.push(...blankOpaque(text).matchAll(usual))
      if (found.length === 0)
        continue
      const lines = testLines(text)
      for (const { index } of found) {
        const kind = lines.get(text.slice(0, index).split('\n').length)
        if (kind)
          return kind
      }
      const inherited = moduleKind(parent, seen)
      if (inherited)
        return inherited
    }
    return undefined
  }

  // The tests a file belongs to. For a helper these are the tests of all files that name it.
  const targetsOf = (path: string, seen: Set<string>): string[] => {
    if (VITEST_FILE.test(path))
      return [path]
    if (RUST_SOURCE.test(path))
      return [`${crateOf(path)}/src`]
    if (seen.has(path))
      return []
    seen.add(path)
    const [dir, stem] = [dirname(path), basename(path).replace(/(?<=.)\..*$/, '')]
    const byDirectory = ['index', 'mod'].includes(stem)
    const name = RegExp.escape(byDirectory ? basename(dir) : stem)
    // `./fixtures`, `./fixtures/index` and `./fixtures/index.js` name the same file, for its neighbours also `./index.js`.
    const neighbour = new RegExp(`["'\`]\\./${RegExp.escape(stem)}(?:\\.\\w+)*["'\`]`)
    const literal = new RegExp(`(?:/${name}${byDirectory ? `(?:/${stem})?` : ''}(?:\\.\\w+)*|["'\`]${name}(?:\\.\\w+)+)["'\`]`)
    const mod = new RegExp(`\\bmod\\s+${name}\\s*;`)
    const others = files.filter((f) => f !== path && (isTestFile(f) || isHelper(f) || RUST_SOURCE.test(f)))
    // Cargo makes a target of every file directly in `tests`, also of a helper there.
    if (RUST_TEST_TARGET.test(path)) {
      const users = others.filter((f) => f.startsWith(`${crateOf(path)}/tests/`) && f.endsWith('.rs') && (mod.test(read(f)) || literal.test(read(f)))).flatMap((f) => targetsOf(f, seen))
      return users.length === 0 || TEST_ATTRIBUTE.test(blankOpaque(read(path))) ? [path, ...users] : users
    }
    let users = others.filter((f) => literal.test(read(f)) || (byDirectory && dirname(f) === dir && neighbour.test(read(f))) || (path.endsWith('.rs') && f.endsWith('.rs') && crateOf(f) === crateOf(path) && mod.test(read(f))))
    // A name put together at run time: everything in the package that names the directory.
    if (users.length === 0 && basename(dir) !== 'tests')
      users = others.filter((f) => crateOf(f) === crateOf(path) && new RegExp(`["'\`/]${RegExp.escape(basename(dir))}["'\`/]`).test(read(f)))
    return users.flatMap((f) => targetsOf(f, seen))
  }

  const chooseSupport = (path: string): void => {
    for (const manifest of files.filter((f) => /^crates\/[^/]+\/Cargo\.toml$/.test(f) && read(f).includes('test-support'))) {
      const targets = files.filter((f) => crateOf(f) === dirname(manifest) && (RUST_TEST_TARGET.test(f) || RUST_SOURCE.test(f)))
      for (const file of targets)
        choose(targetsOf(file, new Set())[0]!, path)
    }
  }

  // The kinds of tests a change inside `src` touches.
  const changedKinds = (path: string, old: string): Set<Kind> => {
    const whole = files.includes(path) ? moduleKind(path) : undefined
    if (whole)
      return new Set([whole])
    const source = git('show', `${head}:${path}`)
    const lines = testLines(source)
    const diff = git('diff', '--no-ext-diff', '--no-textconv', '--no-color', '--unified=0', '--inter-hunk-context=0', '--find-renames', fork, head, '--', old, path)
    const hunks = [...diff.matchAll(/^@@ -\S+ \+(\d+)(?:,(\d+))? @@/gm)]
    // Renamed and otherwise equal.
    if (hunks.length === 0)
      return new Set(lines.values())
    const kinds = new Set<Kind | undefined>()
    for (const [, start, count = '1'] of hunks) {
      const first = Number(start)
      // Where lines were only removed, git gives the line before the gap.
      if (count === '0' && lines.has(first + 1))
        kinds.add(lines.get(first))
      for (let n = first; n < first + Number(count); n++)
        kinds.add(lines.get(n))
    }
    kinds.delete(undefined)
    if (kinds.size === 0 && diff.split('\n').some((l) => l.startsWith('-') && TEST_ATTRIBUTE.test(l))) {
      if (TEST_ATTRIBUTE.test(blankOpaque(source)))
        kinds.add('test')
      else
        removed.push(`${path}: tests inside it`)
    }
    return kinds as Set<Kind>
  }

  const names = git('diff', '--name-status', '-z', '--find-renames', fork, head).split('\0')
  while (names.length > 1) {
    const status = names.shift()!
    const old = names.shift()!
    const path = status.startsWith('R') ? names.shift()! : old
    if (status === 'D') {
      if (isTestFile(path) || isHelper(path) || (RUST_SOURCE.test(path) && TEST_ATTRIBUTE.test(blankOpaque(git('show', `${fork}:${path}`)))))
        removed.push(path)
    } else if (isTestFile(path) || isHelper(path)) {
      const targets = files.includes(path) ? targetsOf(path, new Set()) : []
      targets.forEach((target) => choose(target, path))
      if (targets.length === 0)
        unmatched.push(path)
    } else if (RUST_SOURCE.test(path)) {
      const kinds = changedKinds(path, old)
      if (kinds.size > 0)
        choose(`${crateOf(path)}/src`, path)
      if (kinds.has('support'))
        chooseSupport(path)
    }
  }
  return { chosen, unmatched, removed }
}

// ---- Results and the report ----------------------------------------------

// One process: a Rust test program, or Vitest with the chosen files of one package.
export interface Result {
  unit: string
  round: number
  // How it ended by itself. `null` after a signal, also after ours.
  code: number | null
  seconds: number
  // Number of tests that ran, failed ones included.
  tests: number
  // The names and places of those, from Vitest, where a test can skip itself.
  ran?: string[]
  // Names of the failed tests, or what else went wrong.
  failed: string[]
  // Chosen files or programs that ran no test.
  empty: string[]
  // Stopped because the time of the whole run was up.
  cut: boolean
  // Stopped because it passed its own limit.
  hung: boolean
}

// What the output or the report of a process says. `running` are the tests it was stopped in.
export type Outcome = Pick<Result, 'tests' | 'ran' | 'failed' | 'empty'> & { running?: string[] }

// The last line of `repeat-reporter.ts`.
const END = '"end"'

// How many seconds a program may take in its next round, by what it did so far.
export function limitFor(earlier: Result[], slow: boolean): number {
  const { seconds, times } = slow ? SLOW_LIMIT : LIMIT
  const ended = earlier.find((r) => r.round !== SLOW_ROUND && !r.hung && !r.cut)
  // Without a normal round there is no telling how long the slow one may take, so only the end of the job stops it.
  return ended ? Math.max(seconds, times * ended.seconds) : slow ? Infinity : FIRST_LIMIT
}

// The outcome from the output of a Rust test program.
export function readRustOutput(output: string, unit: string): Outcome {
  // A test may print the output of another test program, so only the end counts.
  const summary = [...output.matchAll(/^test result: .*?(\d+) passed; (\d+) failed;/gm)].at(-1)
  if (!summary) {
    const { failed, running } = readCutRustOutput(output, unit)
    return { tests: 0, failed: [...failed, ...running.map((name) => `${name}: did not end`)], empty: [] }
  }
  const list = output.slice(0, summary.index).split('\nfailures:\n').at(-1)!
  const tests = Number(summary[1]) + Number(summary[2])
  const names = [...list.matchAll(/^ {4}(\S.*)$/gm)].map(([, name]) => `${unit} > ${name}`)
  return {
    tests,
    empty: tests === 0 ? [unit] : [],
    failed: summary[2] === '0' ? [] : names.length > 0 ? names : [`${unit}: ${summary[2]} failed`],
  }
}

// The same from Vitest's JSON report. `files` are the chosen ones, `told` is what `readReporter` gives.
export function readVitestReport(json: string, root: string, files: string[], told: { failed: string[], ended: boolean }): Outcome {
  const { success, testResults } = JSON.parse(json) as { success: boolean, testResults: { name: string, status: string, message: string, assertionResults: { status: string, ancestorTitles: string[], title: string, location?: { line: number, column: number } | null }[] }[] }
  const ran: string[] = []
  // Vitest leaves out a file that its configuration excludes.
  const failed = files.filter((file) => !testResults.some((t) => t.name === `${root}/${file}`)).map((file) => `${file}: not in the report of Vitest`)
  const empty: string[] = []
  // One file can be in there more than once, when several projects of Vitest run it.
  for (const [name, own] of Map.groupBy(testResults, (t) => t.name)) {
    const file = name.replace(`${root}/`, '')
    const status = own.find((t) => t.status !== 'passed')?.status ?? 'passed'
    const message = own.map((t) => t.message).join('')
    const assertionResults = own.flatMap((t) => t.assertionResults)
    const names = assertionResults.filter((a) => !['passed', 'skipped', 'todo', 'disabled'].includes(a.status)).map((a) => [file, ...a.ancestorTitles, a.title].join(' > '))
    const hasRun = ({ status }: { status: string }): boolean => status === 'passed' || status === 'failed'
    const placed = Map.groupBy(assertionResults, ({ ancestorTitles, title, location }) => `${[file, ...ancestorTitles, title].join(' > ')} (${location?.line}:${location?.column})`)
    for (const [test, all] of placed) {
      // A loop can make several tests with one name at one place, in any order.
      if (files.includes(file) && all.some(hasRun) && !all.every(hasRun))
        names.push(`${test}: only some of the tests with this name ran, and there is no telling which`)
    }
    const done = [...placed].flatMap(([test, all]) => all.flatMap((a, i) => hasRun(a) ? [`${test} ${i + 1}`] : []))
    // Vitest also runs files that nobody chose, when the path of a chosen one is a part of theirs. Only their failures count.
    if (files.includes(file))
      ran.push(...done)
    // Failed tests alone leave no message, and a failed suite neither.
    if (status !== 'passed' && (message || (names.length === 0 && !told.failed.some((r) => r.startsWith(`${file} > `)))))
      names.push(`${file}: the file itself`)
    else if (own.some((t) => t.assertionResults.length === 0) && names.length === 0)
      names.push(`${file}: holds no test`)
    // All of its tests are skipped.
    if (files.includes(file) && done.length === 0 && names.length === 0)
      empty.push(file)
    failed.push(...names)
  }
  failed.push(...told.failed)
  if (!told.ended)
    failed.push('Vitest ended before it told every failure')
  if (!success && failed.length === 0)
    failed.push('Vitest reports a failure without a name')
  return { tests: ran.length, ran, failed: [...new Set(failed)], empty }
}

// The failures that `repeat-reporter.ts` wrote so far. `unit` stands for one without a file.
// `ended` is whether it got to the end, so that none can be missing.
export function readReporter(text: string, root: string, unit: string): { failed: string[], ended: boolean } {
  // The last line can be cut off.
  const lines = text.split('\n').slice(0, -1)
  const names = lines.filter((line) => line !== END).map((line) => {
    const [file, what] = JSON.parse(line) as [string, string]
    return `${file.replace(`${root}/`, '') || unit}${what}`
  })
  return { failed: [...new Set(names)], ended: text.endsWith(`${END}\n`) }
}

// What the output of a process that was stopped or crashed says: which tests failed and which still ran.
interface Cut { failed: string[], running: string[] }

// Rust prints `test name ... FAILED`, maybe behind what a child process of another test printed, and after a minute
// that a test still runs.
export function readCutRustOutput(output: string, unit: string): Cut {
  const failed = [...output.matchAll(/test (\S+)(?: - should panic)? \.\.\. FAILED$/gm)]
  const running = [...output.matchAll(/^test (\S.*) has been running for over 60 seconds$/gm)].filter(([, name]) => !output.includes(`test ${name} ... `))
  const [names, still] = [failed, running].map((list) => list.map(([, name]) => `${unit} > ${name}`))
  return { failed: names!, running: still! }
}

const inMinutes = (seconds: number): string => `${+(seconds / 60).toFixed(1)} minutes`

const roundName = (round: number): string => round === SLOW_ROUND ? `${round} (slow)` : `${round}`

const block = (lines: string[]): string[] => ['```text', ...lines, '```']

export function describeSelection({ chosen, unmatched, removed }: Selection): string {
  const targets = Object.entries(chosen)
  const lines = [`Runs every chosen test file ${ROUNDS} times, round ${SLOW_ROUND} with half a processor and small socket buffers.`]
  if (targets.length > 0) {
    lines.push('', 'Chosen, and the changed file that led to it:', '', ...block(targets.map(([target, reasons]) => {
      const other = reasons.filter((r) => r !== target)
      return other.length > 0 ? `${target} <- ${other.join(', ')}` : target
    })))
  }
  if (unmatched.length > 0)
    lines.push('', 'Changed, but no test found that uses it:', '', ...block(unmatched))
  if (removed.length > 0)
    lines.push('', 'Removed, so there is nothing to repeat:', '', ...block(removed))
  return lines.join('\n')
}

// ---- Turns and parts -----------------------------------------------------

export interface Turn { unit: string, round: number }

// What one job did.
export interface Part {
  results: Result[]
  slowness: string[]
  // What it left out after a program hung.
  skipped: Turn[]
  // What went wrong with the job itself.
  broken?: string
}

export interface First extends Part {
  started: number
  selection: Selection
  // The names of the programs, each with the chosen ones it runs. Empty when the build did not end.
  units: Record<string, string[]>
  // What did not fit into the first job, for one more job each.
  parts: Turn[][]
}

const ended = (r: Result): boolean => !r.cut && !r.hung

// The turns still to run. A program that hung gets no more: the result is red anyway, and it would use up the time.
// Nor does a round that was cut off, since a failure in it may not have been told yet.
export function turnsLeft(units: string[], results: Result[]): Turn[] {
  const open = units.filter((unit) => !results.some((r) => r.unit === unit && r.hung))
  return Array.from({ length: ROUNDS }, (_, i) => i + 1)
    .flatMap((round) => open.map((unit) => ({ unit, round })))
    .filter((turn) => !results.some((r) => r.unit === turn.unit && r.round === turn.round))
}

// How many seconds a turn may need, by the rounds its program ended.
export function costOf({ unit, round }: Turn, results: Result[]): number {
  const own = results.filter((r) => r.unit === unit && ended(r) && r.round !== SLOW_ROUND).map((r) => r.seconds)
  return own.length === 0 ? FIRST_LIMIT : Math.max(...own) * (round === SLOW_ROUND ? SLOW_FACTOR : 1) * MARGIN
}

// Deals the turns to as few jobs as can each end theirs in `seconds`, or to the most there may be.
export function deal(turns: Turn[], results: Result[], seconds: number): Turn[][] {
  if (turns.length === 0)
    return []
  const costs = turns.map((turn) => ({ turn, cost: costOf(turn, results) })).sort((a, b) => b.cost - a.cost)
  for (let count = 1; ; count++) {
    const jobs = Array.from({ length: Math.min(count, turns.length) }, () => ({ turns: [] as Turn[], cost: 0 }))
    for (const { turn, cost } of costs) {
      const least = jobs.reduce((a, b) => b.cost < a.cost ? b : a)
      least.turns.push(turn)
      least.cost += cost
    }
    if (count >= Math.min(MAX_PARTS, turns.length) || jobs.every((j) => j.cost <= seconds))
      return jobs.map((j) => j.turns.sort((a, b) => a.round - b.round))
  }
}

// ---- The verdict ---------------------------------------------------------

export interface Verdict {
  red: boolean
  // The first one is the headline.
  reasons: string[]
  text: string
}

// The only way to green: every chosen target has a program, and each program ended each round exactly once,
// by itself and with exit code 0. It looks at nothing that a report, a reporter or an output says.
function allEndedWell({ selection, units }: First, results: Result[]): boolean {
  return Object.keys(selection.chosen).every((target) => Object.values(units).some((targets) => targets.includes(target)))
    && Object.keys(units).every((unit) => Array.from({ length: ROUNDS }, (_, i) => i + 1).every((round) => {
      const [own, ...more] = results.filter((r) => r.unit === unit && r.round === round)
      return own?.code === 0 && !own.cut && !own.hung && more.length === 0
    }))
}

// Every reason makes it red, and nothing takes one away.
// `parts` has a gap for each one that left no result, `jobs` is how GitHub says the first job and the parts ended.
export function judge(first: First | undefined, parts: (Part | undefined)[], jobs: string[]): Verdict {
  const reasons: string[] = []
  const all = [first, ...parts].filter((p) => p !== undefined)
  for (const { broken } of all) {
    if (broken !== undefined)
      reasons.push(`broken: ${broken}`)
  }
  if (!first)
    reasons.push('missing: the first part left no result')
  parts.forEach((part, i) => {
    if (!part)
      reasons.push(`missing: part ${i + 1} of ${parts.length} left no result`)
  })
  if (reasons.length === 0 && jobs.join(' ') !== `success ${parts.length > 0 ? 'success' : 'skipped'}`)
    reasons.push('broken: a job before this one did not succeed, its log says why')
  if (!first)
    return { red: true, reasons: [...reasons, `incomplete: 0 of ${ROUNDS} rounds`], text: '' }

  const { selection } = first
  const units = Object.keys(first.units)
  const chosen = Object.keys(selection.chosen)
  const results = all.flatMap((p) => p.results)
  const finished = results.filter((r) => !r.cut)
  const hung = results.filter((r) => r.hung)
  const skipped = all.flatMap((p) => p.skipped)
  const most = (unit: string): number => {
    const own = finished.filter((r) => r.unit === unit)
    return Math.max(0, new Set(own.flatMap(({ ran = [] }) => ran)).size, ...own.map((r) => r.tests))
  }
  const expected = new Map(units.map((unit) => [unit, most(unit)]))
  // A round that ran fewer tests than there are left some out, such as one that skips itself now and then.
  const ran = results.filter((r) => r.hung || (!r.cut && r.tests === expected.get(r.unit)))
  // By program, or by what was chosen if no program was built.
  const missing = new Map((units.length > 0 ? units : chosen).map((unit) => [unit, Array.from({ length: ROUNDS }, (_, i) => i + 1).filter((round) => {
    const isTurn = (t: Turn): boolean => t.unit === unit && t.round === round
    return results.some((r) => r.cut && isTurn(r)) || ![...ran, ...skipped].some(isTurn)
  })]))
  const notRun = [...missing].filter(([, list]) => list.length > 0)
  const complete = ROUNDS - new Set(notRun.flatMap(([, list]) => list)).size
  if (complete < ROUNDS)
    reasons.push(`incomplete: ${complete} of ${ROUNDS} rounds`)
  if (reasons.length === 0 && finished.length > 0 && finished.every((r) => r.tests === 0 && r.failed.length === 0))
    reasons.push('broken: the chosen files ran no test')

  const rounds = new Map<string, Set<number>>()
  for (const { failed, round } of results)
    failed.forEach((name) => rounds.set(name, (rounds.get(name) ?? new Set()).add(round)))
  const failed = [...rounds.keys()].sort((a, b) => rounds.get(b)!.size - rounds.get(a)!.size)
  if (failed.length > 0)
    reasons.push(`${failed.length} failed at least once`)
  if (reasons.length === 0 && !allEndedWell(first, results))
    reasons.push('broken: not every program ended every round with exit code 0')
  const red = reasons.length > 0

  const roundList = (list: Iterable<number>): string => [...list].sort((a, b) => a - b).map(roundName).join(', ')
  const lines: string[] = []
  if (failed.length > 0)
    lines.push('**Failed**, most often first. The output is in the log of the job that ran the round.', '', ...block(failed.map((name) => `${name}${/: stopped after \S+ minutes$/.test(name) ? ' in' : ':'} round ${roundList(rounds.get(name)!)}`)), '')
  const empty = new Set(finished.flatMap((r) => r.empty))
  if (empty.size > 0)
    lines.push('**Ran no test**, although a changed file led to it:', '', ...block([...empty]), '')
  if (hung.length > 0) {
    lines.push('**Stopped, because it took too long.** The rest of its tests did not run in that round, and that job gave it no more rounds:', '', ...block(all.flatMap((p) => p.results.filter((r) => r.hung).map((r) => {
      const lost = p.skipped.filter((t) => t.unit === r.unit).map((t) => t.round)
      return `${r.unit}: stopped after ${inMinutes(r.seconds)} in round ${roundName(r.round)}${lost.length > 0 ? `, not run because of it: round ${roundList(lost)}` : ''}`
    }))), '')
  }
  if (notRun.length > 0)
    lines.push('**Not run to the end**, because the time was up, its job did not end or some of its tests did not run:', '', ...block(notRun.map(([unit, list]) => `${unit}: ${list.length === ROUNDS ? 'all rounds' : `round ${roundList(list)}`}`)), '')
  const leftOut = new Map<string, number[]>()
  for (const unit of units) {
    const own = finished.filter((r) => r.unit === unit && r.ran && !r.hung)
    for (const test of new Set(own.flatMap((r) => r.ran!))) {
      const without = own.filter((r) => !r.ran!.includes(test)).map((r) => r.round)
      if (without.length > 0)
        leftOut.set(test, without)
    }
  }
  if (leftOut.size > 0)
    lines.push('**Left out in some rounds**, such as a test that skips itself, with its place:', '', ...block([...leftOut].map(([test, list]) => `${test.replace(/ 1$/, '')}: round ${roundList(list)}`)), '')
  if (finished.length > 0) {
    lines.push('| tests | rounds | tests per round | seconds per round | slow round |', '| --- | ---: | ---: | ---: | ---: |')
    for (const unit of units) {
      const own = finished.filter((r) => r.unit === unit)
      const usual = own.filter((r) => r.round !== SLOW_ROUND)
      const slow = own.find((r) => r.round === SLOW_ROUND)
      const mean = usual.reduce((sum, r) => sum + r.seconds, 0) / usual.length
      lines.push(`| ${unit} | ${own.length} | ${Math.max(0, ...own.map((r) => r.tests))} | ${usual.length > 0 ? mean.toFixed(1) : '-'} | ${slow ? slow.seconds.toFixed(1) : '-'} |`)
    }
    const minutes = (limit: typeof LIMIT): string => `${limit.seconds / 60} minutes or ${limit.times} times its first normal round that ended, whichever is longer`
    lines.push('', `A program is stopped after ${minutes(LIMIT)}, in the slow round after ${minutes(SLOW_LIMIT)}, and after ${FIRST_LIMIT / 60} minutes when no normal round ended before, but then in the slow round only when the time of the job is up.`)
  }
  const slowness = all.flatMap((p) => p.slowness)
  if (slowness.length > 0)
    lines.push('', 'The slow round:', '', ...block(slowness))
  if (!red) {
    reasons.push(chosen.length === 0
      ? 'no new or changed tests found'
      : `no failure in ${ROUNDS} rounds${empty.size > 0 ? `, but ${empty.size} of the chosen ran no test` : ''}`)
  }
  return { red, reasons, text: lines.join('\n').trimEnd() }
}

// What a process did in a round. `read` gives what its output or report says, which can only add to what is wrong.
export function resultOf(unit: string, round: number, ended: Pick<Result, 'code' | 'seconds' | 'cut' | 'hung'>, read: () => Outcome): Result {
  const { code, seconds, cut, hung } = ended
  const failed: string[] = []
  let outcome: Outcome = { tests: 0, failed: [], empty: [] }
  try {
    outcome = read()
  } catch (error) {
    failed.push(`${unit}: its result cannot be read: ${(error as Error).message}`)
  }
  const { tests, ran, empty, running = [] } = outcome
  failed.push(...outcome.failed)
  // When the time of the job is up, a test that still runs did nothing wrong.
  if (hung)
    failed.push(...(running.length > 0 ? running : [unit]).map((name) => `${name}: stopped after ${inMinutes(seconds)}`))
  // The shell in the cgroup turns a signal into an exit code above 128.
  else if (!cut && (code === null || code > 128))
    failed.push(`${unit}: ended with ${code === null ? 'a signal' : `signal ${code - 128}`}`)
  else if (!cut && code !== 0 && failed.length === 0)
    failed.push(`${unit}: ended with exit code ${code}`)
  else if (!cut && tests === 0 && failed.length === 0 && empty.length === 0)
    failed.push(`${unit}: left no result`)
  return { unit, round, code, seconds, cut, hung, tests, ...ran ? { ran } : {}, failed, empty }
}

// To the log and, in CI, to the job summary.
function print(markdown: string): void {
  console.log(markdown)
  const summary = process.env['GITHUB_STEP_SUMMARY']
  if (summary)
    appendFileSync(summary, `${markdown}\n\n`)
}

// ---- Running -------------------------------------------------------------

interface Command { cwd: string, command: string, args: string[], env?: Record<string, string> }
interface Unit extends Command {
  name: string
  // The chosen ones it runs.
  targets: string[]
  // Reads the result of a finished process from its output or from the report it wrote.
  read: (output: string) => Outcome
  // The same when it was stopped.
  readCut: (output: string) => Outcome
}

// Runs a command with its output in `log` and stops it and all it started at `deadline`.
// `group` is the file in which `grouped` names the cgroup of the command.
async function execute({ cwd, command, args, env }: Command, log: string, deadline: number, group?: string): Promise<{ code: number | null, stopped: boolean, seconds: number }> {
  const out = openSync(log, 'w')
  const started = Date.now()
  const child = spawn(command, args, { cwd, env: { ...process.env, ...env }, stdio: ['ignore', out, out], detached: true })
  closeSync(out)
  const ifThere = (action: () => void): void => {
    try {
      action()
    } catch (error) {
      // Already gone.
      if (!['ESRCH', 'ENOENT', 'ENODEV'].includes((error as { code?: string }).code!))
        throw error
    }
  }
  // Empty until the command runs in its cgroup.
  const path = (): string => group && existsSync(group) ? readFileSync(group, 'utf8').split('\n')[0]! : ''
  const kill = (): void => {
    if (path())
      ifThere(() => writeFileSync(join(path(), 'cgroup.kill'), '1'))
    ifThere(() => process.kill(-child.pid!, 'SIGKILL'))
  }
  let stopped = false
  const timer = setTimeout(() => {
    stopped = true
    if (group && path())
      ifThere(() => appendFileSync(group, readFileSync(join(path(), 'cpu.stat'))))
    kill()
  }, Math.max(0, deadline - Date.now()))
  const code = await new Promise<number | null>((done, fail) => {
    child.on('error', fail)
    child.on('exit', done)
  }).finally(() => clearTimeout(timer))
  // A process a test left behind must not reach into the next round.
  kill()
  // One that ended by itself just before says how.
  return { code, stopped: stopped && code === null, seconds: (Date.now() - started) / 1000 }
}

const tail = (log: string): string => readFileSync(log, 'utf8').split('\n').slice(-300).join('\n')

// Builds what the chosen tests need, once. Returns undefined when the time was up first.
async function build(targets: string[], dir: string, deadline: number): Promise<Unit[] | undefined> {
  const units: Unit[] = []
  let steps = 0
  const step = async (command: string, args: string[], cwd = ROOT): Promise<string | undefined> => {
    console.log(`$ ${command} ${args.join(' ')}`)
    const log = join(dir, `build-${++steps}.log`)
    const { code, stopped, seconds } = await execute({ cwd, command, args }, log, deadline)
    if (stopped)
      return undefined
    if (code !== 0) {
      console.log(tail(log))
      throw new Error(`the build failed: ${command} ${args.join(' ')}`)
    }
    console.log(`  ${seconds.toFixed(1)} s`)
    return readFileSync(log, 'utf8')
  }

  const vitest = Map.groupBy(targets.filter((t) => VITEST_FILE.test(t)), (file) => {
    let parent = dirname(file)
    while (!existsSync(join(ROOT, parent, 'package.json')))
      parent = dirname(parent)
    return parent
  })
  // The tests of the packages start the native program and may load built packages.
  if ([...vitest.keys()].some((parent) => parent !== '.') && await step('pnpm', ['build:dev']) === undefined)
    return undefined
  for (const [parent, files] of vitest) {
    const json = join(dir, `vitest-${units.length}.json`)
    const failures = join(dir, `vitest-${units.length}.failures`)
    const name = files.length === 1 ? files[0]! : `${files.length} files in ${parent}`
    // The next round must not read this one's.
    const reported = (): ReturnType<typeof readReporter> => {
      const lines = existsSync(failures) ? readFileSync(failures, 'utf8') : ''
      rmSync(failures, { force: true })
      return readReporter(lines, ROOT, name)
    }
    units.push({
      name,
      targets: files,
      cwd: join(ROOT, parent),
      command: join(ROOT, parent, 'node_modules/.bin/vitest'),
      args: ['run', ...files.map((f) => parent === '.' ? f : f.slice(parent.length + 1)), '--reporter=verbose', '--reporter=json', `--reporter=${join(ROOT, 'scripts/repeat-reporter.ts')}`, '--includeTaskLocation', `--outputFile.json=${json}`],
      env: { REPEAT_FAILURES: failures },
      read: () => {
        const told = reported()
        if (!existsSync(json))
          return { tests: 0, failed: told.failed, empty: [] }
        const text = readFileSync(json, 'utf8')
        rmSync(json)
        return readVitestReport(text, ROOT, files, told)
      },
      readCut: () => {
        rmSync(json, { force: true })
        return { tests: 0, failed: reported().failed, empty: [] }
      },
    })
  }

  const crates = Map.groupBy(targets.filter((t) => !VITEST_FILE.test(t)), (t) => t.split('/').slice(0, 2).join('/'))
  if (crates.size > 0 && await step('node', ['scripts/prepare-v8.ts']) === undefined)
    return undefined
  for (const [crate, own] of crates) {
    const wanted = own.flatMap((target) => {
      if (target !== `${crate}/src`)
        return ['--test', /\/tests\/([^/]+)\/main\.rs$/.exec(target)?.[1] ?? basename(target, '.rs')]
      const has = (path: string): boolean => existsSync(join(ROOT, target, path))
      return [...has('lib.rs') ? ['--lib'] : [], ...has('main.rs') || has('bin') ? ['--bins'] : []]
    })
    const output = await step('cargo', ['test', '--no-run', '--message-format=json', '--manifest-path', join(ROOT, crate, 'Cargo.toml'), ...wanted])
    if (output === undefined)
      return undefined
    const programs = output.split('\n').filter((l) => l.startsWith('{"reason":"compiler-artifact"')).map((l) => JSON.parse(l) as { executable: string | null, profile: { test: boolean }, target: { src_path: string } }).filter((a) => a.executable && a.profile.test).map((a) => ({ program: a.executable!, source: a.target.src_path.replace(`${ROOT}/`, '') }))
    for (const target of own) {
      const found = programs.filter(({ source }) => source === target || source.startsWith(`${target}/`))
      if (found.length === 0)
        throw new Error(`cargo built no test program for ${target}`)
      for (const { program, source } of found) {
        const name = target === source ? source : `${target} (${basename(source, '.rs')})`
        units.push({ name, targets: [target], cwd: join(ROOT, crate), command: program, args: [], env: { CARGO_MANIFEST_DIR: join(ROOT, crate) }, read: (output) => readRustOutput(output, name), readCut: (output) => ({ tests: 0, empty: [], ...readCutRustOutput(output, name) }) })
      }
    }
  }
  if (new Set(units.map((u) => u.name)).size < units.length)
    throw new Error('two test programs have the same name')
  return units
}

const SOCKET_BUFFER = '/proc/sys/net/core/wmem_default'

function setSocketBuffer(bytes: number): void {
  execFileSync('sudo', ['-n', 'sysctl', '-q', '-w', `net.core.wmem_default=${bytes}`], { stdio: ['ignore', 'ignore', 'inherit'] })
}

// What a new Unix socket really gets.
function realSocketBuffer(): number {
  const code = 'import socket; print(socket.socketpair()[0].getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF))'
  return Number(execFileSync('python3', ['-c', code], { encoding: 'utf8' }))
}

// The same command in a cgroup of its own, in the slow round with half a processor.
// The file `group` gets the path of the cgroup, its processor limit and at the end its counters.
function grouped({ cwd, command, args, env }: Command, group: string, slow: boolean): Command {
  const script = 'file=$1; shift; group=/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup); { echo "$group"; cat "$group/cpu.max" 2>/dev/null || echo; } > "$file"; "$@"; code=$?; cat "$group/cpu.stat" >> "$file"; exit $code'
  const processors = availableParallelism()
  return {
    cwd,
    command: 'systemd-run',
    args: ['--user', '--scope', '--quiet', '--collect', ...slow ? ['--property=CPUQuota=50%'] : [], '--', 'sh', '-c', script, 'sh', group, command, ...args],
    // Rust and Vitest would count the limit as one processor and run the tests one by one.
    env: { ...env, ...slow ? { RUST_TEST_THREADS: `${processors}`, VITEST_MAX_WORKERS: `${Math.max(1, processors - 1)}` } : {} },
  }
}

// Whether the shell in the cgroup got as far as writing its processor limit to that file.
export function hasCpuLimit(group: string): boolean {
  return /^(?:max|\d+) \d+$/.test(group.split('\n')[1] ?? '')
}

// The limit and the counters in the file that `grouped` writes.
export function readCpuStat(group: string): string {
  const [, limit, ...counters] = group.split('\n')
  if (limit !== SLOW_CPU)
    throw new Error(`the slow round ran with the processor limit "${limit}" instead of "${SLOW_CPU}"`)
  const value = (name: string): number => Number(counters.find((l) => l.startsWith(`${name} `))?.split(' ')[1] ?? Number.NaN)
  return `cpu.max ${limit}, nr_throttled ${value('nr_throttled')} of nr_periods ${value('nr_periods')}, throttled_usec ${value('throttled_usec')}, usage_usec ${value('usage_usec')}`
}

let logs = 0

// Runs a program once and stops it at `deadline` or at its own limit, which follows from `earlier`.
async function takeTurn(unit: Unit, round: number, dir: string, earlier: Result[], deadline: number, slowness: string[]): Promise<Result> {
  const slow = round === SLOW_ROUND
  const usualBuffer = readFileSync(SOCKET_BUFFER, 'utf8').trim()
  try {
    if (slow) {
      setSocketBuffer(SLOW_SOCKET_BUFFER)
      const real = realSocketBuffer()
      if (real !== SLOW_SOCKET_BUFFER)
        throw new Error(`the slow round has socket buffers of ${real} bytes instead of ${SLOW_SOCKET_BUFFER}`)
      const line = `socket buffer (SO_SNDBUF of a new Unix socket): ${real} bytes, usually ${usualBuffer}`
      if (!slowness.includes(line)) {
        slowness.push(line)
        console.log(line)
      }
    }
    const log = join(dir, `turn-${++logs}.log`)
    const group = join(dir, `turn-${logs}.cgroup`)
    const limit = limitFor(earlier.filter((r) => r.unit === unit.name), slow)
    const end = Math.min(deadline, Date.now() + limit * 1000)
    const { code, stopped, seconds } = await execute(grouped(unit, group, slow), log, end, group)
    const cut = stopped && end === deadline
    const hung = stopped && !cut
    if (!stopped && !existsSync(group)) {
      console.log(tail(log))
      throw new Error('could not start the tests in a cgroup of their own')
    }
    const output = readFileSync(log, 'utf8')
    const result = resultOf(unit.name, round, { code, seconds, cut, hung }, () => stopped ? unit.readCut(output) : unit.read(output))
    const ending = cut ? 'stopped, the time is up' : hung ? `stopped, it took too long, ${result.failed.length} failed` : `${result.tests} tests, ${result.failed.length} failed`
    console.log(`round ${roundName(round)}: ${unit.name}: ${ending}, ${seconds.toFixed(1)} s`)
    // The time can be up before the cgroup is there and its limit is known.
    if (slow && (!cut || (existsSync(group) && hasCpuLimit(readFileSync(group, 'utf8'))))) {
      slowness.push(`${unit.name}: ${readCpuStat(readFileSync(group, 'utf8'))}`)
      console.log(`  ${slowness.at(-1)}`)
    }
    if (cut || result.failed.length > 0)
      console.log(`::group::Output of round ${roundName(round)}: ${unit.name}\n${tail(log)}\n::endgroup::`)
    return result
  } finally {
    if (slow)
      setSocketBuffer(Number(usualBuffer))
  }
}

// Builds, runs the first two rounds, and the rest too if it fits. What does not is dealt to more jobs.
async function runFirst(first: First, dir: string, minutes: number): Promise<void> {
  const deadline = first.started + minutes * 60_000
  const units = await build(Object.keys(first.selection.chosen), dir, deadline)
  if (!units)
    return
  first.units = Object.fromEntries(units.map((u) => [u.name, u.targets]))
  const names = Object.keys(first.units)
  // Another job needs about as long before its first turn.
  const seconds = (deadline - Date.now() - (MARGIN - 1) * (Date.now() - first.started)) / 1000
  const { results, slowness } = first
  for (let turns = turnsLeft(names, results); turns.length > 0; turns = turnsLeft(names, results)) {
    const [turn] = turns
    // Another job has more time for what may not fit.
    const needed = (turn!.round > SLOW_ROUND ? turns : [turn!]).reduce((sum, t) => sum + costOf(t, results), 0)
    if (needed * 1000 > deadline - Date.now())
      break
    results.push(await takeTurn(units.find((u) => u.name === turn!.unit)!, turn!.round, dir, results, deadline, slowness))
  }
  const hung = new Set(results.filter((r) => r.hung).map((r) => r.unit))
  first.skipped = turnsLeft([...hung], results.filter((r) => !r.hung)).filter((t) => !results.some((r) => r.hung && r.unit === t.unit && r.round === t.round))
  first.parts = deal(turnsLeft(names, results), results, seconds)
  if (first.parts.length > 0)
    console.log(`The rest does not fit into this job. ${first.parts.length} more get it.`)
}

async function runPart(part: Part, turns: Turn[], first: First, dir: string, deadline: number): Promise<void> {
  const units = await build([...new Set(turns.flatMap((t) => first.units[t.unit]!))], dir, deadline)
  for (const { unit, round } of units ? turns : []) {
    if (part.results.some((r) => r.unit === unit && r.hung)) {
      part.skipped.push({ unit, round })
      continue
    }
    if (Date.now() >= deadline)
      continue
    const program = units!.find((u) => u.name === unit)
    if (!program)
      throw new Error(`this job did not build ${unit}`)
    part.results.push(await takeTurn(program, round, dir, [...first.results, ...part.results], deadline, part.slowness))
  }
}

if (import.meta.main) {
  const [command, ...args] = process.argv.slice(2)
  const [dir = '', second = '', third = ''] = args
  const readJson = <T>(name: string): T | undefined => existsSync(join(dir, name)) ? JSON.parse(readFileSync(join(dir, name), 'utf8')) as T : undefined
  const writeOutput = (line: string): void => {
    if (process.env['GITHUB_OUTPUT'])
      appendFileSync(process.env['GITHUB_OUTPUT'], `${line}\n`)
  }
  // Also after an error, which the summary then names.
  const keep = async (part: Part, name: string, work: () => Promise<void>): Promise<void> => {
    try {
      await work()
    } catch (error) {
      part.broken = (error as Error).message
      console.log(`::error::broken: ${part.broken}`)
      process.exitCode = 1
    }
    writeFileSync(join(dir, name), JSON.stringify(part))
  }

  if (command === 'select' && args.length === 3) {
    mkdirSync(third)
    const selection = selectTests(ROOT, dir, second)
    const count = Object.keys(selection.chosen).length
    const first: First = { started: Date.now(), selection, units: {}, parts: [], results: [], slowness: [], skipped: [] }
    if (count === 0 && selection.unmatched.length > 0) {
      first.broken = 'a test file changed but no test was found'
      console.log(`::error::broken: ${first.broken}`)
      process.exitCode = 1
    }
    writeFileSync(join(third, 'first.json'), JSON.stringify(first))
    console.log(describeSelection(selection))
    writeOutput(`chosen=${count}`)
  } else if (command === 'first' && Number(second) > 0) {
    const first = readJson<First>('first.json')!
    await keep(first, 'first.json', () => runFirst(first, resolve(dir), Number(second)))
    writeOutput(`parts=${JSON.stringify(first.parts.map((_, i) => i + 1))}`)
  } else if (command === 'part' && Number(second) > 0 && Number(third) > 0) {
    const first = readJson<First>('first.json')!
    const part: Part = { results: [], slowness: [], skipped: [] }
    await keep(part, `part-${second}.json`, () => runPart(part, first.parts[Number(second) - 1]!, first, resolve(dir), Number(third) * 1000))
  } else if (command === 'summary' && args.length === 2) {
    const first = readJson<First>('first.json')
    const { red, reasons, text } = judge(first, first?.parts.map((_, i) => readJson<Part>(`part-${i + 1}.json`)) ?? [], second.split(' '))
    print([`### Repeated tests: ${reasons.join(', ')}`, text, first ? describeSelection(first.selection) : ''].filter((t) => t).join('\n\n'))
    if (red) {
      reasons.forEach((reason) => console.log(`::error::${reason}`))
      process.exitCode = 1
    }
  } else {
    console.error('usage: see the head of this file')
    process.exit(1)
  }
}
