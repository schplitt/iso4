#!/usr/bin/env node
/* eslint-disable no-console */
// Runs the test files a PR adds or changes 20 times (.github/workflows/repeat-tests.yml). Red when a test
// fails in any round and when not every round ended.
//
// The verdict only looks at how each program ended and at its result file, never at what its tests print. That holds for
// tests that are unstable or wrong by mistake, also ones that end the program early or print anything they like, not
// for a test made to forge the file. It does not notice
// - a test inside `crates/*/src` that a PR only turns on, such as by removing a `#[cfg(...)]` line above it,
// - a Rust test file outside of `src` and `tests` that only `Cargo.toml` names,
// - a test that is skipped in every round, beside others in its file that ran,
// - that a loop makes only one of several tests with the same title in each round, and not always the same one,
// - an error that a test hides: this job sees what Vitest and the Rust test program report. An error that a test does not
//   wait for, catches itself or throws while the process is ending stays unseen, such as the panic of a Rust thread when
//   the test does not look at how it ended. The known cases of Vitest are in `repeat-runner.ts`.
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
import type { End } from './repeat-reporter.ts'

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

// ---- What a round did ----------------------------------------------------

// What the result file of one process says: the failures, and for each of its targets which tests passed.
// `ran` is missing when the file is not complete, `open` are tests that are known and did not end.
// `places` holds for each test that passed or failed what stays the same when tests above it are missing.
export interface Told { failed: string[], ran?: Record<string, string[]>, failedTests?: number, places?: Record<string, Record<string, string>>, open?: string[] }

// One process: a Rust test program, or Vitest with the chosen files of one package.
export interface Result extends Omit<Told, 'open'> {
  unit: string
  round: number
  // How it ended by itself. `null` after a signal, also after ours.
  code: number | null
  seconds: number
  // Stopped because the time of the job was up, or because it passed its own limit.
  stopped?: 'job' | 'limit'
}

// How many seconds a program may take in its next round, by what it did so far.
export function limitFor(earlier: Result[], slow: boolean): number {
  const { seconds, times } = slow ? SLOW_LIMIT : LIMIT
  const ended = earlier.find((r) => r.round !== SLOW_ROUND && !r.stopped)
  // Without a normal round there is no telling how long the slow one may take, so only the end of the job stops it.
  return ended ? Math.max(seconds, times * ended.seconds) : slow ? Infinity : FIRST_LIMIT
}

// The file libtest writes with `--logfile`, a line for each test that ended. `names` are all tests of the program.
export function readRustResult(text: string, unit: string, target: string, names: string[], ignored: string[]): Told {
  const open = new Set(names)
  const failed: string[] = []
  const passed: string[] = []
  const lines = text.split('\n')
  let clear = lines.pop() === ''
  for (const line of lines) {
    const name = line.split(' ').at(-1)!
    const known = open.delete(name)
    if (line.startsWith('failed'))
      failed.push(`${unit} > ${name}`)
    else if (line === `ok ${name}`)
      passed.push(name)
    // An ignored test has its reason in front of its name.
    clear &&= known && (ignored.includes(name) ? /^ignored(?:: .*)? \S+$/.test(line) : [`ok ${name}`, `failed ${name}`].includes(line))
  }
  return { failed, open: [...open], ...clear && open.size === 0 ? { ran: { [target]: passed.sort() }, failedTests: failed.length, places: { [target]: Object.fromEntries(names.filter((name) => !ignored.includes(name)).map((name) => [name, name])) } } : {} }
}

// The file of `repeat-reporter.ts`. `files` are the chosen ones.
export function readVitestResult(text: string, unit: string, root: string, files: string[]): Told {
  const nameOf = (file: string): string => file.replace(`${root}/`, '') || unit
  // The last line can be cut off.
  const lines = text.split('\n').slice(0, -1).map((line) => JSON.parse(line) as [file: string, what: string] | End)
  const failed = lines.filter((l) => Array.isArray(l)).map(([file, what]) => `${nameOf(file)}${what}`)
  const end = lines.at(-1)
  // Everything before the last line is a failure.
  if (!text.endsWith('\n') || !end || Array.isArray(end) || !lines.slice(0, -1).every((l) => Array.isArray(l)))
    return { failed: [...new Set(failed)] }
  for (const { file, tests } of end.files)
    failed.push(...tests.filter((t) => !['passed', 'skipped'].includes(t.state)).map((t) => [nameOf(file), ...t.titles].join(' > ')))
  // The position tells tests with the same titles at the same place apart.
  const idOf = (project: string, { titles, place }: { titles: string[], place: string }, i: number): string => `${titles.join(' > ')} (${place}) ${JSON.stringify([project, i + 1, titles])}`
  const places: Record<string, Record<string, string>> = {}
  const ran = Object.fromEntries(files.map((file) => {
    const own = end.files.filter((f) => f.file === `${root}/${file}`)
    if (own.length === 0 || own.some((f) => f.tests.length === 0))
      failed.push(`${file}: Vitest found no test in it`)
    places[file] = Object.fromEntries(own.flatMap(({ project, tests }) => tests.flatMap((t, i) => t.state === 'skipped' ? [] : [[idOf(project, t, i), JSON.stringify([project, t.place, t.titles])]])))
    return [file, own.flatMap(({ project, tests }) => tests.flatMap((t, i) => t.state === 'passed' ? [idOf(project, t, i)] : [])).sort()]
  }))
  if (end.reason !== 'passed' && failed.length === 0)
    failed.push(`${unit}: Vitest ended as ${end.reason}`)
  const failedTests = files.flatMap((file) => end.files.filter((f) => f.file === `${root}/${file}`)).flatMap((f) => f.tests).filter((t) => !['passed', 'skipped'].includes(t.state)).length
  return { failed: [...new Set(failed)], ran, failedTests, places }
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

// `read` can only add to what is wrong.
export function resultOf(unit: string, round: number, ended: Pick<Result, 'code' | 'seconds' | 'stopped'>, read: () => Told): Result {
  const { code, seconds, stopped } = ended
  let told: Told = { failed: [] }
  try {
    told = read()
  } catch (error) {
    told.failed.push(`${unit}: its result file cannot be read: ${(error as Error).message}`)
  }
  const { failed, ran, failedTests, places, open = [] } = told
  if (stopped === 'limit')
    failed.push(`${unit}: stopped after ${inMinutes(seconds)}${open.length > 0 ? `, ${open.length} tests had not ended, such as ${open.slice(0, 3).join(', ')}` : ''}`)
  // The shell in the cgroup turns a signal into an exit code above 128.
  else if (!stopped && (code === null || code > 128))
    failed.push(`${unit}: ended with ${code === null ? 'a signal' : `signal ${code - 128}`}`)
  else if (!stopped && failed.length === 0 && (code !== 0 || !ran))
    failed.push(`${unit}: ended with exit code ${code}${ran ? '' : ' and without a complete result'}`)
  return { unit, round, code, seconds, failed, ...stopped ? { stopped } : {}, ...ran ? { ran } : {}, ...failedTests === undefined ? {} : { failedTests }, ...places ? { places } : {} }
}

// ---- Turns and parts -----------------------------------------------------

export interface Turn { unit: string, round: number }

// What one job did.
export interface Part {
  // When the tests were chosen, the same for all jobs of one plan.
  started: number
  results: Result[]
  slowness: string[]
  // What went wrong with the job itself.
  broken?: string
}

export interface First extends Part {
  selection: Selection
  // The names of the programs, each with the chosen ones it runs. Empty when the build did not end.
  units: Record<string, string[]>
  // What did not fit into the first job, for one more job each.
  parts: Turn[][]
}

const ALL_ROUNDS = Array.from({ length: ROUNDS }, (_, i) => i + 1)

// The turns still to run. A program that passed its limit gets no more: the result is red anyway, and it would use up
// the time. Nor does a round that the end of a job stopped, since a failure in it may not have been told yet.
export function turnsLeft(units: string[], results: Result[]): Turn[] {
  const open = units.filter((unit) => !results.some((r) => r.unit === unit && r.stopped === 'limit'))
  return ALL_ROUNDS.flatMap((round) => open.map((unit) => ({ unit, round })))
    .filter((turn) => !results.some((r) => r.unit === turn.unit && r.round === turn.round))
}

// How many seconds a turn may need, by the rounds its program ended.
export function costOf({ unit, round }: Turn, results: Result[]): number {
  const own = results.filter((r) => r.unit === unit && !r.stopped && r.round !== SLOW_ROUND).map((r) => r.seconds)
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
  reasons: string[]
  text: string
}

// The only way to green: each chosen target has a program, and each program ended every round exactly once, by itself,
// with exit code 0, a complete result, no failure and the same tests as in its other rounds.
function allGood({ selection, units }: First, results: Result[]): boolean {
  return Object.keys(selection.chosen).every((target) => Object.values(units).flat().includes(target))
    && Object.keys(units).every((unit) => ALL_ROUNDS.every((round) => {
      const own = results.filter((r) => r.unit === unit && r.round === round)
      const usual = results.find((r) => r.unit === unit)!
      return own.length === 1 && own.every((r) => r.code === 0 && !r.stopped && r.failed.length === 0 && r.ran && JSON.stringify(r.ran) === JSON.stringify(usual.ran))
    }))
}

// Every reason makes it red. `parts` has a gap for each one that left no result, `jobs` is how GitHub says the first
// job and the parts ended.
export function judge(first: First | undefined, parts: (Part | undefined)[], jobs: string[]): Verdict {
  const all = [first, ...parts].filter((p) => p !== undefined)
  const reasons = all.flatMap(({ broken }) => broken === undefined ? [] : [`broken: ${broken}`])
  if (!first)
    return { red: true, reasons: [...reasons, 'missing: the first job left no result'], text: '' }
  parts.forEach((part, i) => {
    if (!part)
      reasons.push(`missing: part ${i + 1} of ${parts.length} left no result`)
  })
  if (reasons.length === 0 && jobs.join(' ') !== `success ${parts.length > 0 ? 'success' : 'skipped'}`)
    reasons.push('broken: a job before this one did not succeed, its log says why')

  const results = all.flatMap((p) => p.results)
  const chosen = Object.keys(first.selection.chosen)
  // By program, or by what was chosen if no program was built.
  const units = Object.keys(first.units).length > 0 ? Object.keys(first.units) : chosen
  const roundsOf = (test: (r: Result) => boolean): string => results.filter(test).map((r) => r.round).sort((a, b) => a - b).map(roundName).join(', ')
  const lines: string[] = []
  const list = (title: string, items: string[]): void => {
    if (items.length > 0)
      lines.push(title, '', ...block(items), '')
  }

  const failed = [...new Set(results.flatMap((r) => r.failed))]
  if (failed.length > 0)
    reasons.push(`${failed.length} failed at least once`)
  list('**Failed.** The output is in the log of the job that ran the round.', failed.map((name) => `${name}: round ${roundsOf((r) => r.failed.includes(name))}`))

  // The job in which a program passed its limit left out the later rounds on purpose. The first job plans none for others then.
  const leftOut = (unit: string, round: number): boolean => all.some((part, i) => part.results.some((r) => r.unit === unit && r.stopped === 'limit')
    && (i === 0 || first.parts[parts.indexOf(part)]!.some((t) => t.unit === unit && t.round === round)))
  const left = units.map((unit) => ({ unit, rounds: ALL_ROUNDS.filter((round) => {
    const own = results.filter((r) => r.unit === unit && r.round === round)
    return own.length === 0 || own.some((r) => r.stopped === 'job')
  }) })).filter((u) => u.rounds.length > 0)
  const incomplete = new Set(left.flatMap(({ unit, rounds }) => rounds.filter((round) => !leftOut(unit, round))))
  if (incomplete.size > 0)
    reasons.push(`incomplete: ${ROUNDS - incomplete.size} of ${ROUNDS} rounds`)
  list('**Not run to the end**, because the time was up, the program was stopped in another round, or its job ended before it could tell:', left.map(({ unit, rounds }) => `${unit}: ${rounds.length === ROUNDS ? 'all rounds' : `round ${rounds.map(roundName).join(', ')}`}`))

  // Only for the two lists below, not for the verdict: here a round with a failure counts too, if its result is complete.
  // A test that failed is already in the list of failures. Its name can also be that of a test that was skipped or missing, so a
  // test on the same line must have run. Tests that a loop makes on one line stay mixed up.
  const told = units.flatMap((unit) => {
    const own = results.filter((r) => r.unit === unit && r.ran)
    return [...new Set(own.flatMap((r) => Object.keys(r.ran!)))].map((target) => {
      const placeOf = Object.fromEntries(own.flatMap((r) => Object.entries(r.places?.[target] ?? {})))
      const placesIn = new Map(own.map((r) => [r, new Set(Object.values(r.places?.[target] ?? {}))]))
      const failedIn = (r: Result, id: string): boolean => placesIn.get(r)!.has(placeOf[id]!) && r.failed.some((name) => [unit, target].some((of) => {
        const test = `${of} > ${id}`
        return test.startsWith(name) && /^(?: \(\w+:\w+\) \[.*)?$/s.test(test.slice(name.length))
      }))
      const passed = [...new Set(own.flatMap((r) => r.ran![target] ?? []))]
      const testFailed = own.some((r) => r.failed.some((name) => [unit, target].some((of) => name.startsWith(`${of} > `)) && !name.endsWith(': an error in the suite, outside of its tests')))
      return {
        unsteady: passed.flatMap((id) => {
          const without = own.filter((r) => !r.ran![target]?.includes(id) && !failedIn(r, id))
          return without.length > 0 ? [`${unit} > ${target === unit ? '' : `${target} > `}${id}: not in round ${roundsOf((r) => without.includes(r))}`] : []
        }),
        empty: passed.length === 0 && !testFailed ? [(first.units[unit]?.length ?? 1) > 1 ? target : unit] : [],
      }
    })
  })

  const full = results.filter((r) => r.ran && r.failed.length === 0)
  const tests = units.flatMap((unit) => {
    const own = full.filter((r) => r.unit === unit)
    const idsOf = new Map(own.map((r) => [r, new Set(Object.entries(r.ran!).flatMap(([target, ids]) => ids.map((id) => target === unit ? id : `${target} > ${id}`)))]))
    return [...new Set([...idsOf.values()].flatMap((ids) => [...ids]))].flatMap((id) => {
      const without = own.filter((r) => !idsOf.get(r)!.has(id))
      return without.length > 0 ? [`${unit} > ${id}: not in round ${roundsOf((r) => without.includes(r))}`] : []
    })
  })
  if (tests.length > 0)
    reasons.push('not the same tests in every round')
  list('**Did not pass in every round**, such as a test that skips itself:', told.flatMap((t) => t.unsteady))

  // A target can have several programs, and a program several targets.
  const nothing = units.flatMap((unit) => {
    const own = full.filter((r) => r.unit === unit)
    const empty = own.length > 0 ? Object.keys(own[0]!.ran!).filter((target) => own.every((r) => !r.ran![target]?.length)) : []
    return (first.units[unit]?.length ?? 1) > 1 ? empty : empty.map(() => unit)
  })
  if (reasons.length === 0 && chosen.length > 0 && full.every((r) => Object.values(r.ran!).every((ids) => ids.length === 0)))
    reasons.push('broken: the chosen files ran no test')
  list('**Ran no test**, although a changed file led to it:', told.flatMap((t) => t.empty))

  if (reasons.length === 0 && !allGood(first, results))
    reasons.push('broken: not every program ended every round well')
  const red = reasons.length > 0

  const ended = results.filter((r) => !r.stopped)
  if (ended.length > 0) {
    lines.push('| tests | rounds | tests per round | seconds per round | slow round |', '| --- | ---: | ---: | ---: | ---: |')
    for (const unit of units) {
      const own = ended.filter((r) => r.unit === unit)
      const usual = own.filter((r) => r.round !== SLOW_ROUND)
      const slow = own.find((r) => r.round === SLOW_ROUND)
      // A round without a complete result does not tell how many there are. Known gap: a test that fails in one try and then
      // skips itself is not counted.
      const counts = own.filter((r) => r.ran).map((r) => Object.values(r.ran!).flat().length + (r.failedTests ?? 0))
      const mean = usual.reduce((sum, r) => sum + r.seconds, 0) / usual.length
      lines.push(`| ${unit} | ${own.length} | ${counts.length > 0 ? Math.max(...counts) : '-'} | ${usual.length > 0 ? mean.toFixed(1) : '-'} | ${slow ? slow.seconds.toFixed(1) : '-'} |`)
    }
    const minutes = (limit: typeof LIMIT): string => `${limit.seconds / 60} minutes or ${limit.times} times its first normal round that ended, whichever is longer`
    lines.push('', `A program is stopped after ${minutes(LIMIT)}, in the slow round after ${minutes(SLOW_LIMIT)}, and after ${FIRST_LIMIT / 60} minutes when no normal round ended before, but then in the slow round only when the time of the job is up.`)
  }
  const slowness = all.flatMap((p) => p.slowness)
  if (slowness.length > 0)
    lines.push('', 'The slow round:', '', ...block(slowness))
  if (!red)
    reasons.push(chosen.length === 0 ? 'no new or changed tests found' : `no failure in ${ROUNDS} rounds${nothing.length > 0 ? `, but ${nothing.length} ran no test` : ''}`)
  return { red, reasons, text: lines.join('\n').trimEnd() }
}

// To the log and, in CI, to the job summary.
function print(markdown: string): void {
  console.log(markdown)
  const summary = process.env['GITHUB_STEP_SUMMARY']
  if (summary)
    appendFileSync(summary, `${markdown}\n\n`)
}

// ---- Running -------------------------------------------------------------

export interface Command { cwd: string, command: string, args: string[], env?: Record<string, string> }
export interface Unit extends Command {
  name: string
  // The chosen ones it runs.
  targets: string[]
  // How it gets the path of its result file.
  takes: '--logfile' | 'REPEAT_RESULT'
  read: (text: string) => Told
}

// A program with its result file at `path`. The way it gets there only works inside its own process, so a copy of
// it that a test starts with the same arguments cannot write to the file.
export function withResult({ cwd, command, args, env, takes }: Unit, path: string): Command {
  const run = takes === '--logfile' ? 'exec "$@" --logfile "$path"' : 'export REPEAT_RESULT="$path"; exec "$@"'
  return { cwd, command: 'sh', args: ['-c', `path=/proc/self/task/$$/root$1; shift; ${run}`, 'sh', path, command, ...args], ...env ? { env } : {} }
}

export function vitestUnit(parent: string, files: string[]): Unit {
  const name = files.length === 1 ? files[0]! : `${files.length} files in ${parent}`
  return {
    name,
    targets: files,
    cwd: join(ROOT, parent),
    command: join(ROOT, parent, 'node_modules/.bin/vitest'),
    args: ['run', ...files.map((f) => parent === '.' ? f : f.slice(parent.length + 1)), '--reporter=verbose', `--reporter=${join(ROOT, 'scripts/repeat-reporter.ts')}`, '--includeTaskLocation'],
    takes: 'REPEAT_RESULT',
    read: (text) => readVitestResult(text, name, ROOT, files),
  }
}

// `list` gives what the program prints for `--list`, before any test runs.
export function rustUnit(name: string, target: string, cwd: string, program: string, list: (...args: string[]) => string): Unit {
  const [names, ignored] = [[], ['--ignored']].map((more) => list('--list', '--format=terse', ...more).split('\n').filter((l) => l).map((line) => {
    if (!line.endsWith(': test'))
      throw new Error(`${name} does not list its tests: ${line}`)
    return line.slice(0, -': test'.length)
  }))
  return { name, targets: [target], cwd, command: program, args: [], env: { CARGO_MANIFEST_DIR: cwd }, takes: '--logfile', read: (text) => readRustResult(text, name, target, names!, ignored!) }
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
  for (const [parent, files] of vitest)
    units.push(vitestUnit(parent, files))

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
        const cwd = join(ROOT, crate)
        units.push(rustUnit(name, target, cwd, program, (...args) => execFileSync(program, args, { cwd, env: { ...process.env, CARGO_MANIFEST_DIR: cwd }, encoding: 'utf8', timeout: 60_000 })))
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

// The new cgroup lies beside the one of this script, so a memory limit on that one, as `heavy` sets it on a developer's
// computer, would not hold for the tests. They get what is left of it, without the file cache, which gives way.
function memoryLimit(own: string): string[] {
  const max = existsSync(join(own, 'memory.max')) ? readFileSync(join(own, 'memory.max'), 'utf8').trim() : 'max'
  if (max === 'max')
    return []
  const stat = readFileSync(join(own, 'memory.stat'), 'utf8')
  const cache = [...stat.matchAll(/^(?:in)?active_file (\d+)$/gm)].reduce((sum, [, bytes]) => sum + Number(bytes), 0)
  const left = Number(max) - (Number(readFileSync(join(own, 'memory.current'), 'utf8')) - cache)
  // At the limit the whole program ends, not only one of its processes.
  return [`--property=MemoryMax=${left}`, '--property=OOMPolicy=stop']
}

const ownCgroup = (): string => `/sys/fs/cgroup${readFileSync('/proc/self/cgroup', 'utf8').trim().replace(/^.*?:.*?:/, '')}`

// The same command in a cgroup of its own, in the slow round with half a processor.
// The file `group` gets the path of the cgroup, its processor limit and at the end its counters.
export function grouped({ cwd, command, args, env }: Command, group: string, slow: boolean, own = ownCgroup()): Command {
  const script = 'file=$1; shift; group=/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup); { echo "$group"; cat "$group/cpu.max" 2>/dev/null || echo; } > "$file"; "$@"; code=$?; cat "$group/cpu.stat" >> "$file"; exit $code'
  const processors = availableParallelism()
  return {
    cwd,
    command: 'systemd-run',
    // It would turn `$$` into `$`.
    args: ['--user', '--scope', '--quiet', '--collect', '--expand-environment=no', ...slow ? ['--property=CPUQuota=50%'] : [], ...memoryLimit(own), '--', 'sh', '-c', script, 'sh', group, command, ...args],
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
    const path = join(dir, `turn-${logs}.result`)
    rmSync(path, { force: true })
    const { code, stopped: killed, seconds } = await execute(grouped(withResult(unit, path), group, slow), log, end, group)
    const stopped = !killed ? undefined : end === deadline ? 'job' : 'limit'
    if (!stopped && !existsSync(group)) {
      console.log(tail(log))
      throw new Error('could not start the tests in a cgroup of their own')
    }
    const result = resultOf(unit.name, round, { code, seconds, ...stopped ? { stopped } : {} }, () => existsSync(path) ? unit.read(readFileSync(path, 'utf8')) : { failed: [] })
    const ending = stopped === 'job' ? 'stopped, the time is up' : `${stopped ? 'stopped, it took too long' : `${Object.values(result.ran ?? {}).flat().length} tests passed`}, ${result.failed.length} failed`
    console.log(`round ${roundName(round)}: ${unit.name}: ${ending}, ${seconds.toFixed(1)} s`)
    // It can be stopped before the cgroup is there and its limit is known.
    if (slow && (!stopped || (existsSync(group) && hasCpuLimit(readFileSync(group, 'utf8'))))) {
      slowness.push(`${unit.name}: ${readCpuStat(readFileSync(group, 'utf8'))}`)
      console.log(`  ${slowness.at(-1)}`)
    }
    if (stopped || result.failed.length > 0)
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
  first.parts = deal(turnsLeft(names, results), results, seconds)
  if (first.parts.length > 0)
    console.log(`The rest does not fit into this job. ${first.parts.length} more get it.`)
}

async function runPart(part: Part, turns: Turn[], first: First, dir: string, deadline: number): Promise<void> {
  const units = await build([...new Set(turns.flatMap((t) => first.units[t.unit]!))], dir, deadline)
  for (const { unit, round } of units ? turns : []) {
    if (part.results.some((r) => r.unit === unit && r.stopped === 'limit'))
      continue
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
  // A file that is cut off counts as missing.
  const readJson = <T>(name: string): T | undefined => {
    try {
      return JSON.parse(readFileSync(join(dir, name), 'utf8')) as T
    } catch {
      return undefined
    }
  }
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
    const first: First = { started: Date.now(), selection, units: {}, parts: [], results: [], slowness: [] }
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
    const part: Part = { started: first.started, results: [], slowness: [] }
    await keep(part, `part-${second}.json`, () => runPart(part, first.parts[Number(second) - 1]!, first, resolve(dir), Number(third) * 1000))
  } else if (command === 'summary' && args.length === 2) {
    const first = readJson<First>('first.json')
    // When all jobs are run again, a part that does not get to its end leaves the file of the earlier run.
    const parts = first?.parts.map((_, i) => readJson<Part>(`part-${i + 1}.json`)).map((part) => part?.started === first.started ? part : undefined) ?? []
    const { red, reasons, text } = judge(first, parts, second.split(' '))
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
