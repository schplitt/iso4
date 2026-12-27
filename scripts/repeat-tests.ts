#!/usr/bin/env node
/* eslint-disable no-console */
// Runs the test files a PR adds or changes 20 times (.github/workflows/repeat-tests.yml). Red when a test
// fails in a round, unless it fails in the same way without the PR, and when not every round ended.
//
// node scripts/repeat-tests.ts select <base commit> <head commit> <new directory>
// node scripts/repeat-tests.ts first <that directory> <minutes since select>
// node scripts/repeat-tests.ts part <that directory> <number> <deadline>
// node scripts/repeat-tests.ts compare <that directory> <results of the jobs before>
// node scripts/repeat-tests.ts base <that directory> <base commit> <deadline>
// node scripts/repeat-tests.ts summary <that directory> <results of the jobs before>
//
// A deadline is in seconds since 1970. `select` and `first` leave `first.json`, each `part` its `part-<number>.json`
// and `base` a `base.json`. `compare` says whether `base` is worth a run.

import { execFileSync, spawn } from 'node:child_process'
import { appendFileSync, closeSync, existsSync, mkdirSync, openSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { availableParallelism } from 'node:os'
import { basename, dirname, join, resolve } from 'node:path'
import process from 'node:process'
import { stripVTControlCharacters } from 'node:util'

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

// Where the item at `start` ends: at its `;` or at the brace that closes its body, a field or an argument also at its comma.
function itemEnd(code: string, start: number): number {
  const item = ITEM.test(code.slice(start, start + 200))
  let depth = 0
  let end = start
  for (; end < code.length; end++) {
    const c = code[end]!
    if ('([{'.includes(c))
      depth++
    else if (')]}'.includes(c))
      depth--
    if (depth < 0 || (depth === 0 && (c === ';' || c === '}' || (c === ',' && !item))))
      break
  }
  return end
}

const ATTRIBUTES = /(?:#\[(?:[^[\]]|\[[^[\]]*\])*\]\s*)+/g

// For each line of a Rust file, from 1, whether it only exists in tests.
export function testLines(source: string): Map<number, Kind> {
  const code = blankOpaque(source)
  const lineAt = (index: number): number => code.slice(0, index).split('\n').length
  const lines = new Map<number, Kind>()
  let end = 0
  for (const { 0: attributes, index } of code.matchAll(ATTRIBUTES)) {
    const start = index + attributes.length
    if (index < end)
      continue
    const kind = attributeKind(source.slice(index, start))
    if (!kind)
      continue
    end = itemEnd(code, start)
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
  seconds: number
  // Number of tests that ran, failed ones included.
  tests: number
  // The names of those, from Vitest, where a test can skip itself.
  ran?: string[]
  // Names of the failed tests, or what else went wrong.
  failed: string[]
  // Chosen files or programs that ran no test.
  empty: string[]
  // Stopped because the time of the whole run was up.
  cut: boolean
  // Stopped because it passed its own limit.
  hung: boolean
  // For the names in `failed` that are a test which ended by itself.
  failures?: Record<string, Failure>
}

export interface Failure {
  // The Vitest file, or the Rust target as in `Selection.chosen`.
  target: string
  // The name its program knows it by.
  test: string
  // Where it is in its file, both from 1. Only from Vitest.
  line?: number
  column?: number
  // Why it failed, from Vitest with the stack, but without line numbers.
  message: string
}

type Outcome = Pick<Result, 'tests' | 'ran' | 'failed' | 'empty' | 'failures'>

// How many seconds a program may take in its next round, by what it did so far.
export function limitFor(earlier: Result[], slow: boolean): number {
  const { seconds, times } = slow ? SLOW_LIMIT : LIMIT
  const ended = earlier.find((r) => r.round !== SLOW_ROUND && !r.hung && !r.cut)
  return ended ? Math.max(seconds, times * ended.seconds) : FIRST_LIMIT
}

// The outcome from the output of a Rust test program.
export function readRustOutput(output: string, unit: string, target = unit): Outcome {
  // A test may print the output of another test program, so only the end counts.
  const summary = [...output.matchAll(/^test result: .*?(\d+) passed; (\d+) failed;/gm)].at(-1)
  if (!summary) {
    const { failed, running } = readCutRustOutput(output, unit)
    return { tests: 0, failed: [...failed, ...running.map((name) => `${name}: did not end`)], empty: [] }
  }
  const list = output.slice(0, summary.index).split('\nfailures:\n').at(-1)!
  const tests = Number(summary[1]) + Number(summary[2])
  const names = summary[2] === '0' ? [] : [...list.matchAll(/^ {4}(\S.*)$/gm)].map(([, name]) => name!)
  const failures: Record<string, Failure> = {}
  for (const name of names) {
    const own = output.split(`\n---- ${name} stdout ----\n`).at(-1)!.split(/\n---- .* stdout ----\n|\nfailures:\n/)[0]!
    // What follows the message, such as a log, stays part of it: there is no telling where the message ends.
    const panics = own.replace(/^note: run with `RUST_BACKTRACE=.*$/gm, '').split(/^thread '.*' (?:\(\d+\) )?panicked at (?=.+:\d+:\d+:$)/m).slice(1).map((p) => p.replace(/^(.+):\d+:\d+:$/m, '$1:').trimEnd())
    const message = panics.length > 0 ? panics.join('\n') : /^Error: [\s\S]*/m.exec(own)?.[0].trimEnd()
    if (message !== undefined)
      failures[`${unit} > ${name}`] = { target, test: name, message }
  }
  return { tests, empty: tests === 0 ? [unit] : [], failed: names.map((name) => `${unit} > ${name}`), failures }
}

// The same from Vitest's JSON report. `files` are the chosen ones, which Vitest leaves out if its configuration excludes them.
// `output` is what Vitest printed.
export function readVitestReport(json: string, root: string, files: string[], output = ''): Outcome {
  const { testResults } = JSON.parse(json) as { testResults: { name: string, status: string, message: string, assertionResults: { status: string, ancestorTitles: string[], title: string, failureMessages?: string[], location?: { line: number, column: number } | null }[] }[] }
  const ran: string[] = []
  const failed: string[] = []
  const failures: Record<string, Failure> = {}
  const all = testResults.flatMap(({ name, assertionResults }) => assertionResults.map((a) => [name.replace(`${root}/`, ''), ...a.ancestorTitles, a.title].join(' > ')))
  const twice = new Set(all.filter((name, i) => all.indexOf(name) !== i))
  const empty = files.filter((file) => !testResults.some((t) => t.name === `${root}/${file}`))
  for (const { name, status, message, assertionResults } of testResults) {
    const file = name.replace(`${root}/`, '')
    const names = assertionResults.filter((a) => a.status === 'failed').map(({ ancestorTitles, title, failureMessages = [], location }) => {
      const name = [file, ...ancestorTitles, title].join(' > ')
      const message = failureMessages.map((m) => stripVTControlCharacters(m).replace(/^(\s+at (?:.*[\s(])?(?:file:\/\/|node:|\/)(?:[^\s()]*|[^()\n]*\.[cm]?[jt]sx?)):\d+:\d+(\)?)$/gm, '$1$2').replaceAll(`${root}/`, '')).join('\n')
      // Of two tests with one name there is no telling which it was.
      if (message && location && !twice.has(name))
        failures[name] = { target: file, test: [...ancestorTitles, title].join(' '), ...location, message }
      return name
    })
    const own = assertionResults.filter((a) => a.status === 'passed' || a.status === 'failed').map((a) => [file, ...a.ancestorTitles, a.title].join(' > '))
    ran.push(...own)
    // Failed tests alone leave no message.
    if (status === 'failed' && (names.length === 0 || message) && !message.startsWith('No test suite found'))
      names.push(`${file}: the file itself`)
    if (own.length === 0 && names.length === 0)
      empty.push(file)
    failed.push(...names)
  }
  // The report has no word about a hook that fails in a suite inside a file.
  const suites = Number(/^⎯+ Failed Suites (\d+) ⎯+$/m.exec(stripVTControlCharacters(output))?.[1] ?? 0)
  if (suites > testResults.filter((t) => t.status === 'failed' && t.message).length)
    failed.push(`${files.join(', ')}: an error in a suite, outside of its tests`)
  return { tests: ran.length, ran, failed, empty, failures }
}

// What the output of a process that was stopped or crashed says: which tests failed and which still ran.
interface Cut { failed: string[], running: string[] }

// Rust prints `test name ... FAILED`, and after a minute that a test still runs.
export function readCutRustOutput(output: string, unit: string): Cut {
  const failed = [...output.matchAll(/^test (\S.*) \.\.\. FAILED/gm)]
  const running = [...output.matchAll(/^test (\S.*) has been running for over 60 seconds$/gm)].filter(([, name]) => !output.includes(`test ${name} ... `))
  const [names, still] = [failed, running].map((list) => list.map(([, name]) => `${unit} > ${name}`))
  return { failed: names!, running: still! }
}

// The same for Vitest's `× file:4:3 > name 12ms`, with the file as in its JSON report.
export function readCutVitestOutput(output: string, directory: string): Cut {
  const failed = [...stripVTControlCharacters(output).matchAll(/^\s+× (.+?\.(?:test|spec)\.\w+)(?::\d+:\d+)?( > .+?)(?: \d+ms)?$/gm)].map(([, file, name]) => `${directory === '.' ? '' : `${directory}/`}${file}${name}`)
  return { failed, running: [] }
}

const inMinutes = (seconds: number): string => `${+(seconds / 60).toFixed(1)} minutes`

const roundName = (round: number): string => round === SLOW_ROUND ? `${round} (slow)` : `${round}`

const block = (lines: string[]): string[] => ['```text', ...lines, '```']

export function describeSelection({ chosen, unmatched, removed }: Selection): string {
  const targets = Object.entries(chosen)
  const lines = [`Runs the test files this PR adds or changes ${ROUNDS} times, round ${SLOW_ROUND} with half a processor and small socket buffers.`]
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
export function turnsLeft(units: string[], results: Result[]): Turn[] {
  const open = units.filter((unit) => !results.some((r) => r.unit === unit && r.hung))
  return Array.from({ length: ROUNDS }, (_, i) => i + 1)
    .flatMap((round) => open.map((unit) => ({ unit, round })))
    .filter((turn) => !results.some((r) => ended(r) && r.unit === turn.unit && r.round === turn.round))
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

// Why each test failed on the base, by its name.
export type Seen = Record<string, string[]>

export interface Verdict {
  red: boolean
  // The first one is the headline.
  reasons: string[]
  text: string
  // The failed tests, if they alone make this red and each could be compared with the base.
  comparable: Record<string, Failure[]>
}

// `parts` has a gap for each one that left no result, `jobs` is how GitHub says the jobs before ended.
export function judge(first: First | undefined, parts: (Part | undefined)[], jobs: string[], seen: Seen = {}): Verdict {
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
  if (reasons.length === 0 && jobs.some((job) => job !== 'success' && !(job === 'skipped' && parts.length === 0)))
    reasons.push('broken: a job before this one did not succeed, its log says why')
  if (!first)
    return { red: true, reasons, text: '', comparable: {} }

  const { selection } = first
  const units = Object.keys(first.units)
  const chosen = Object.keys(selection.chosen)
  const results = all.flatMap((p) => p.results)
  const finished = results.filter((r) => !r.cut)
  const hung = results.filter((r) => r.hung)
  const skipped = all.flatMap((p) => p.skipped)
  const most = (unit: string): number => {
    const own = finished.filter((r) => r.unit === unit)
    return Math.max(0, new Set(own.flatMap(({ ran = [] }) => ran.map((name, i) => `${name} ${ran.slice(0, i).filter((n) => n === name).length}`))).size, ...own.map((r) => r.tests))
  }
  const expected = new Map(units.map((unit) => [unit, most(unit)]))
  // A round that ran fewer tests than there are left some out, such as one that skips itself now and then.
  const ran = results.filter((r) => r.hung || (!r.cut && r.tests === expected.get(r.unit)))
  // By program, or by what was chosen if no program was built.
  const missing = new Map((units.length > 0 ? units : chosen).map((unit) => [unit, Array.from({ length: ROUNDS }, (_, i) => i + 1).filter((round) => ![...ran, ...skipped].some((t) => t.unit === unit && t.round === round))]))
  const notRun = [...missing].filter(([, list]) => list.length > 0)
  const complete = ROUNDS - new Set(notRun.flatMap(([, list]) => list)).size
  if (complete < ROUNDS)
    reasons.push(`incomplete: ${complete} of ${ROUNDS} rounds`)
  if (reasons.length === 0 && finished.length > 0 && finished.every((r) => r.tests === 0 && r.failed.length === 0))
    reasons.push('broken: the chosen files ran no test')

  const rounds = new Map<string, Set<number>>()
  for (const { failed, round } of results)
    failed.forEach((name) => rounds.set(name, (rounds.get(name) ?? new Set()).add(round)))
  // Every way in which a test failed, or nothing if one of them is not known.
  const waysOf = (name: string): Failure[] => {
    const ways = results.filter((r) => r.failed.includes(name)).map((r) => r.failures?.[name])
    return ways.every((way) => way !== undefined) ? ways : []
  }
  const isKnown = (name: string): boolean => {
    const ways = waysOf(name)
    return ways.length > 0 && ways.every(({ message }) => Object.hasOwn(seen, name) && seen[name]!.includes(message))
  }
  const names = [...rounds.keys()].sort((a, b) => rounds.get(b)!.size - rounds.get(a)!.size)
  const [known, failed] = [names.filter(isKnown), names.filter((name) => !isKnown(name))]
  const comparable = reasons.length === 0 && failed.every((name) => waysOf(name).length > 0) ? Object.fromEntries(failed.map((name) => [name, waysOf(name)])) : {}
  if (failed.length > 0)
    reasons.push(`${failed.length} failed at least once`)
  const red = reasons.length > 0

  const roundList = (list: Iterable<number>): string => [...list].sort((a, b) => a - b).map(roundName).join(', ')
  const listFailed = (list: string[]): string[] => block(list.map((name) => `${name}${/: stopped after \S+ minutes$/.test(name) ? ' in' : ':'} round ${roundList(rounds.get(name)!)}`))
  const lines: string[] = []
  if (known.length > 0)
    lines.push('**Known failure**, not from this PR. The test itself is unchanged and failed on the base in the same way:', '', ...listFailed(known), '')
  if (failed.length > 0)
    lines.push('**Failed**, most often first. The output is in the log of the job that ran the round.', '', ...listFailed(failed), '')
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
    lines.push('', `A program is stopped after ${minutes(LIMIT)}, in the slow round after ${minutes(SLOW_LIMIT)}, and in its first round after ${FIRST_LIMIT / 60} minutes.`)
  }
  const slowness = all.flatMap((p) => p.slowness)
  if (slowness.length > 0)
    lines.push('', 'The slow round:', '', ...block(slowness))
  if (!red) {
    reasons.push(chosen.length === 0
      ? 'no new or changed tests'
      : known.length > 0
        ? `no new failure in ${ROUNDS} rounds, ${known.length} known`
        : `no failure in ${ROUNDS} rounds${empty.size > 0 ? `, but ${empty.size} of the chosen ran no test` : ''}`)
  }
  return { red, reasons, text: lines.join('\n').trimEnd(), comparable }
}

// ---- Failures the base has too -------------------------------------------

// The text of each Rust test called `name`, with its attributes, or undefined where its end is not certain.
function rustTests(source: string, name: string): (string | undefined)[] {
  const code = blankOpaque(source)
  const start = new RegExp(`^(?:pub\\b(?:\\([^)]*\\))?\\s*)?(?:async\\s+)?fn\\s+${RegExp.escape(name)}\\b`)
  return [...code.matchAll(ATTRIBUTES)].flatMap(({ 0: attributes, index }) => {
    const item = index + attributes.length
    if (!TEST_ATTRIBUTE.test(attributes) || !start.test(code.slice(item)))
      return []
    const end = itemEnd(code, item) + 1
    // What follows is no new item, so a brace in the signature was taken for the end.
    return [/^\s*[^\s\w#}]/.test(code.slice(end)) ? undefined : source.slice(index, end)]
  })
}

// The text of a test in the checkout `root`, without the code around it such as a neighbour or a helper.
// Undefined when it is not there or not certain. `installed` is a checkout with its packages, which only the base has.
export function testText({ target, test, line, column }: Failure, root: string, installed: string): string | undefined {
  if (!VITEST_FILE.test(target)) {
    const directory = join(root, target.endsWith('/src') ? target : dirname(target.replace(/\/main\.rs$/, '')))
    const files = existsSync(directory) ? readdirSync(directory, { recursive: true, encoding: 'utf8' }).filter((f) => f.endsWith('.rs')) : []
    const found = files.flatMap((f) => rustTests(readFileSync(join(directory, f), 'utf8'), test.split('::').at(-1)!))
    // The same name in two modules is not worth telling apart.
    return found.length === 1 ? found[0] : undefined
  }
  if (!existsSync(join(root, target)) || line === undefined || column === undefined)
    return undefined
  const ts = createRequire(join(installed, 'package.json'))('typescript') as typeof import('typescript')
  const file = ts.createSourceFile(target, readFileSync(join(root, target), 'utf8'), ts.ScriptTarget.Latest)
  const position = file.getLineStarts()[line - 1]! + column - 1
  let text: string | undefined
  // Ends with the innermost statement around the place where Vitest saw the test.
  const visit = (node: import('typescript').Node): void => {
    if (position < node.getStart(file) || position >= node.end)
      return
    if (ts.isExpressionStatement(node))
      text = node.getText(file)
    ts.forEachChild(node, visit)
  }
  visit(file)
  return text
}

const nameOnly = (failure: Failure): string => JSON.stringify([failure.target, failure.test, failure.line, failure.column])

// Whether a failed test may be one the base has too: the PR did not add it and left its text as it was.
export function mayBeKnown(ways: Failure[], root: string, baseRoot: string): boolean {
  return [...new Map(ways.map((way) => [nameOnly(way), way])).values()].every((way) => {
    const text = testText(way, root, baseRoot)
    if (text === undefined)
      return false
    // Where Vitest sees it on the base shows only when it runs there, so this is just a first look.
    return VITEST_FILE.test(way.target)
      ? existsSync(join(baseRoot, way.target)) && readFileSync(join(baseRoot, way.target), 'utf8').includes(text)
      : testText(way, baseRoot, baseRoot) === text
  })
}

// Runs the failed tests of each program on the base until each failed there in every way it did with the PR.
// `take` runs the tests `only` once, or returns undefined when the time is up. `isSame` compares the text of a test.
export async function compare(failed: Record<string, Failure[]>, units: string[], rounds: number[], take: (unit: string, round: number, only: string[]) => Promise<Result | undefined>, isSame: (way: Failure, onBase: Failure) => boolean): Promise<Seen> {
  const seen: Seen = {}
  for (const unit of units) {
    const names = Object.keys(failed).filter((name) => name.startsWith(`${unit} > `))
    // First the rounds in which they failed.
    for (const round of new Set([...rounds, ...Array.from({ length: ROUNDS }, (_, i) => i + 1)])) {
      const open = names.filter((name) => failed[name]!.some(({ message }) => !seen[name]?.includes(message)))
      const result = open.length > 0 ? await take(unit, round, [...new Set(open.map((name) => failed[name]![0]!.test))]) : undefined
      if (!result || result.hung)
        break
      for (const [name, onBase] of Object.entries(result.failures ?? {})) {
        if (open.includes(name) && isSame(failed[name]![0]!, onBase))
          (seen[name] ??= []).push(onBase.message)
      }
    }
  }
  return seen
}

// What a process that ended with `code` or was stopped did. `outcome` is what its output or its
// report says, `running` the tests it was stopped in.
export function resultOf(unit: string, round: number, ended: { code: number | null, seconds: number, cut: boolean, hung: boolean }, output: string, outcome: Outcome, running: string[] = []): Result {
  const { code, seconds, cut, hung } = ended
  const failed = [...outcome.failed]
  // When the time of the job is up, a test that still runs did nothing wrong.
  if (hung)
    failed.push(...(running.length > 0 ? running : [unit]).map((name) => `${name}: stopped after ${inMinutes(seconds)}`))
  if (!cut && !hung) {
    if (code === 0 && outcome.tests === 0 && failed.length === 0 && outcome.empty.length === 0)
      throw new Error(`${unit} ended without an error but left no result`)
    // Vitest's report does not have these.
    if (code !== 0 && /^⎯+ Unhandled Errors? ⎯+$/m.test(stripVTControlCharacters(output)))
      failed.push(`${unit}: an error outside of its tests`)
    // The shell in the cgroup turns a signal into an exit code above 128.
    if (code === null || code > 128 || (code !== 0 && failed.length === 0 && outcome.empty.length === 0))
      failed.push(`${unit}: ended with ${code !== null && code > 128 ? `signal ${code - 128}` : `exit code ${code}`}`)
  }
  return { unit, round, seconds, cut, hung, ...outcome, failed }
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
  readCut: (output: string) => Cut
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
  return { code, stopped, seconds: (Date.now() - started) / 1000 }
}

const tail = (log: string): string => readFileSync(log, 'utf8').split('\n').slice(-300).join('\n')

// Builds in the checkout `root` what the chosen tests need, once. `apart` gives each Vitest file a program of its own.
// Returns undefined when the time was up first.
async function build(targets: string[], dir: string, deadline: number, root = ROOT, apart = false): Promise<Unit[] | undefined> {
  const units: Unit[] = []
  let steps = readdirSync(dir).filter((f) => f.startsWith('build-')).length
  const step = async (command: string, args: string[], cwd = root): Promise<string | undefined> => {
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
    while (!existsSync(join(root, parent, 'package.json')))
      parent = dirname(parent)
    return parent
  })
  // The tests of the packages start the native program and may load built packages.
  if ([...vitest.keys()].some((parent) => parent !== '.') && await step('pnpm', ['build:dev']) === undefined)
    return undefined
  // The verbose reporter prints a failure at once, so it is there when the time is up in the middle of a file.
  for (const [parent, files] of [...vitest].flatMap(([p, all]): [string, string[]][] => apart ? all.map((f) => [p, [f]]) : [[p, all]])) {
    const json = join(dir, `vitest-${units.length}.json`)
    units.push({
      name: files.length === 1 ? files[0]! : `${files.length} files in ${parent}`,
      targets: files,
      cwd: join(root, parent),
      command: join(root, parent, 'node_modules/.bin/vitest'),
      args: ['run', ...files.map((f) => parent === '.' ? f : f.slice(parent.length + 1)), '--reporter=verbose', '--reporter=json', '--includeTaskLocation', `--outputFile.json=${json}`],
      read: (output) => {
        if (!existsSync(json))
          return { tests: 0, failed: [], empty: [] }
        const text = readFileSync(json, 'utf8')
        // The next round must not read this one's.
        rmSync(json)
        return readVitestReport(text, root, files, output)
      },
      readCut: (output) => {
        rmSync(json, { force: true })
        return readCutVitestOutput(output, parent)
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
      const has = (path: string): boolean => existsSync(join(root, target, path))
      return [...has('lib.rs') ? ['--lib'] : [], ...has('main.rs') || has('bin') ? ['--bins'] : []]
    })
    const output = await step('cargo', ['test', '--no-run', '--message-format=json', '--manifest-path', join(root, crate, 'Cargo.toml'), ...wanted])
    if (output === undefined)
      return undefined
    const programs = output.split('\n').filter((l) => l.startsWith('{"reason":"compiler-artifact"')).map((l) => JSON.parse(l) as { executable: string | null, profile: { test: boolean }, target: { src_path: string } }).filter((a) => a.executable && a.profile.test).map((a) => ({ program: a.executable!, source: a.target.src_path.replace(`${root}/`, '') }))
    for (const target of own) {
      const found = programs.filter(({ source }) => source === target || source.startsWith(`${target}/`))
      if (found.length === 0)
        throw new Error(`cargo built no test program for ${target}`)
      for (const { program, source } of found) {
        const name = target === source ? source : `${target} (${basename(source, '.rs')})`
        units.push({ name, targets: [target], cwd: join(root, crate), command: program, args: [], env: { CARGO_MANIFEST_DIR: join(root, crate) }, read: (output) => readRustOutput(output, name, target), readCut: (output) => readCutRustOutput(output, name) })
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
    const { running, ...failed } = stopped ? unit.readCut(output) : { running: [], failed: [] }
    const outcome = stopped ? { tests: 0, empty: [], ...failed } : unit.read(output)
    const result = resultOf(unit.name, round, { code, seconds, cut, hung }, output, outcome, running)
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
    const left = deadline - Date.now()
    if (left <= 0 || (turn!.round > SLOW_ROUND && turns.reduce((sum, t) => sum + costOf(t, results), 0) * 1000 > left))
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

async function runBase(failed: Record<string, Failure[]>, base: string, dir: string, deadline: number, rounds: number[]): Promise<Seen> {
  const root = join(dir, 'base')
  execFileSync('git', ['worktree', 'add', '--detach', root, base], { cwd: ROOT, stdio: 'inherit' })
  const install = await execute({ cwd: root, command: 'pnpm', args: ['install', '--frozen-lockfile'] }, join(dir, 'install.log'), deadline)
  if (install.code !== 0)
    throw new Error('the dependencies of the base could not be installed')
  const changed = Object.keys(failed).filter((name) => !mayBeKnown(failed[name]!, ROOT, root))
  // One of these is enough for red.
  if (changed.length > 0) {
    console.log(`Not compared with the base, because these tests are new or changed:\n${changed.join('\n')}`)
    return {}
  }
  const units = await build([...new Set(Object.values(failed).flat().map((f) => f.target))], dir, deadline, root, true) ?? []
  const results: Result[] = []
  return compare(failed, units.map((u) => u.name), rounds, async (name, round, tests) => {
    if (Date.now() >= deadline)
      return undefined
    const unit = units.find((u) => u.name === name)!
    const only = VITEST_FILE.test(unit.targets[0]!) ? ['-t', `^(?:${tests.map((t) => RegExp.escape(t)).join('|')})$`] : [...tests, '--exact']
    results.push(await takeTurn({ ...unit, args: [...unit.args, ...only] }, round, dir, results, deadline, []))
    return results.at(-1)
  }, (way, onBase) => {
    const text = testText(way, ROOT, root)
    return text !== undefined && text === testText(onBase, root, root)
  })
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
  const verdict = (jobs: string[]): Verdict => {
    const first = readJson<First>('first.json')
    return judge(first, first?.parts.map((_, i) => readJson<Part>(`part-${i + 1}.json`)) ?? [], jobs, readJson<Seen>('base.json'))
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
  } else if (command === 'compare' && args.length === 2) {
    writeOutput(`compare=${Object.keys(verdict(second.split(' ')).comparable).length > 0}`)
  } else if (command === 'base' && args.length === 3) {
    const { comparable } = verdict(['success'])
    const failedIn = [readJson<First>('first.json')!, ...readJson<First>('first.json')!.parts.map((_, i) => readJson<Part>(`part-${i + 1}.json`)!)].flatMap((p) => p.results).filter((r) => r.failed.length > 0).map((r) => r.round)
    try {
      writeFileSync(join(dir, 'base.json'), JSON.stringify(await runBase(comparable, second, resolve(dir), Number(third) * 1000, failedIn)))
    } catch (error) {
      // Then no failure is known, and the summary is red.
      console.log(`::warning::not compared with the base: ${(error as Error).message}`)
    }
  } else if (command === 'summary' && args.length === 2) {
    const first = readJson<First>('first.json')
    const { red, reasons, text } = verdict(second.split(' '))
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
