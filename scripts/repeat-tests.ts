#!/usr/bin/env node
/* eslint-disable no-console */
// Runs the test files a PR adds or changes 20 times and lists the tests that failed.
// Report only: exits 1 only when something is broken, neither for a failed test
// nor when the time is up (.github/workflows/repeat-tests.yml runs it).
//
// node scripts/repeat-tests.ts select <base commit> <head commit> <new directory>
// node scripts/repeat-tests.ts run <same directory> <minutes since select>

import { execFileSync, spawn } from 'node:child_process'
import { appendFileSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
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
  seconds: number
  // Number of tests that ran, failed ones included.
  tests: number
  // Names of the failed tests, or what else went wrong.
  failed: string[]
  // Chosen files or programs that ran no test.
  empty: string[]
  // Stopped because the time of the whole run was up.
  cut: boolean
  // Stopped because it passed its own limit.
  hung: boolean
}

type Outcome = Pick<Result, 'tests' | 'failed' | 'empty'>

// How many seconds a program may take in its next round, by what it did so far.
export function limitFor(earlier: Result[], slow: boolean): number {
  const { seconds, times } = slow ? SLOW_LIMIT : LIMIT
  // A round that hung says nothing about how long the program needs.
  const ended = earlier.find((r) => r.round !== SLOW_ROUND && !r.hung)
  if (ended)
    return Math.max(seconds, times * ended.seconds)
  return earlier.some((r) => r.hung) ? seconds : FIRST_LIMIT
}

// The outcome from the output of a Rust test program.
export function readRustOutput(output: string, unit: string): Outcome {
  // A test may print the output of another test program, so only the end counts.
  const summary = [...output.matchAll(/^test result: .*?(\d+) passed; (\d+) failed;/gm)].at(-1)
  if (!summary)
    return { tests: 0, failed: readCutRustOutput(output, unit), empty: [] }
  const list = output.slice(0, summary.index).split('\nfailures:\n').at(-1)!
  const tests = Number(summary[1]) + Number(summary[2])
  return {
    tests,
    empty: tests === 0 ? [unit] : [],
    failed: summary[2] === '0' ? [] : [...list.matchAll(/^ {4}(\S.*)$/gm)].map(([, name]) => `${unit} > ${name}`),
  }
}

// The same from Vitest's JSON report. `files` are the chosen ones, which Vitest leaves out if its configuration excludes them.
export function readVitestReport(json: string, root: string, files: string[]): Outcome {
  const { testResults } = JSON.parse(json) as { testResults: { name: string, status: string, message: string, assertionResults: { status: string, ancestorTitles: string[], title: string }[] }[] }
  let tests = 0
  const failed: string[] = []
  const empty = files.filter((file) => !testResults.some((t) => t.name === `${root}/${file}`))
  for (const { name, status, message, assertionResults } of testResults) {
    const file = name.replace(`${root}/`, '')
    const names = assertionResults.filter((a) => a.status === 'failed').map((a) => [file, ...a.ancestorTitles, a.title].join(' > '))
    const ran = assertionResults.filter((a) => a.status === 'passed').length + names.length
    tests += ran
    if (status === 'failed' && names.length === 0 && !message.startsWith('No test suite found'))
      names.push(`${file}: the file itself`)
    if (ran === 0 && names.length === 0)
      empty.push(file)
    failed.push(...names)
  }
  return { tests, failed, empty }
}

// What a process had printed when it was stopped or crashed. Rust: `test name ... FAILED`, and which test a program hangs in.
export function readCutRustOutput(output: string, unit: string): string[] {
  const failed = [...output.matchAll(/^test (\S.*) \.\.\. FAILED/gm)].map(([, name]) => `${unit} > ${name}`)
  const hanging = [...output.matchAll(/^test (\S.*) has been running for over 60 seconds$/gm)].filter(([, name]) => !output.includes(`test ${name} ... `))
  return [...failed, ...hanging.map(([, name]) => `${unit} > ${name}: did not end`)]
}

// The same for Vitest's `× file > name 12ms`, with the file as in its JSON report.
export function readCutVitestOutput(output: string, directory: string): string[] {
  return [...stripVTControlCharacters(output).matchAll(/^\s+× (.+?\.(?:test|spec)\.\w+ > .+?)(?: \d+ms)?$/gm)].map(([, name]) => directory === '.' ? name! : `${directory}/${name}`)
}

const roundName = (round: number): string => round === SLOW_ROUND ? `${round} (slow)` : `${round}`

const block = (lines: string[]): string[] => ['```text', ...lines, '```']

export function describeSelection({ chosen, unmatched, removed }: Selection): string {
  const targets = Object.entries(chosen)
  const lines = [`Report only. Runs the test files this PR adds or changes ${ROUNDS} times, round ${SLOW_ROUND} with half a processor and small socket buffers.`]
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

// `results` holds one entry per process that was started. Throws when not a single test ran although no time was missing.
export function report(units: string[], results: Result[]): { heading: string, text: string } {
  const finished = results.filter((r) => !r.cut)
  const notRun = units.flatMap((unit) => {
    const missing = Array.from({ length: ROUNDS }, (_, i) => i + 1).filter((round) => !finished.some((r) => r.unit === unit && r.round === round))
    return missing.length > 0 ? [`${unit}: ${missing.length === ROUNDS ? 'all rounds' : `round ${missing.map(roundName).join(', ')}`}`] : []
  })
  if (finished.length > 0 && notRun.length === 0 && finished.every((r) => r.tests === 0 && r.failed.length === 0))
    throw new Error('the chosen files ran no test')

  const rounds = new Map<string, number[]>()
  for (const { failed, round } of results) {
    for (const name of new Set(failed))
      rounds.set(name, [...rounds.get(name) ?? [], round])
  }
  const empty = new Set(finished.flatMap((r) => r.empty))
  const heading = finished.length === 0 && rounds.size === 0
    ? 'Repeated tests: nothing was measured, because the time was up before a round ended'
    : rounds.size > 0
      ? `Repeated tests: ${rounds.size} failed at least once`
      : `Repeated tests: no failure${notRun.length > 0 ? ' in the rounds that ran' : ''}${empty.size > 0 ? `, but ${empty.size} of the chosen ran no test` : ''}`

  const lines: string[] = []
  if (rounds.size > 0) {
    lines.push('**Failed**, most often first. The output is in the log of this job.', '', ...block([...rounds]
      .sort(([, a], [, b]) => b.length - a.length)
      .map(([name, list]) => `${name}: round ${list.map(roundName).join(', ')}`)), '')
  }
  if (empty.size > 0)
    lines.push('**Ran no test**, although a changed file led to it:', '', ...block([...empty]), '')
  const hung = finished.filter((r) => r.hung)
  if (hung.length > 0) {
    lines.push('**Stopped, because it took too long.** The rest of its tests did not run in that round:', '', ...block(hung.map((r) => `${r.unit}: round ${roundName(r.round)}, after ${r.seconds.toFixed(0)} s`)), '')
  }
  if (notRun.length > 0)
    lines.push('**Not run to the end**, because the time was up:', '', ...block(notRun), '')
  if (finished.length > 0) {
    lines.push('| tests | rounds | tests per round | seconds per round | slow round |', '| --- | ---: | ---: | ---: | ---: |')
    for (const unit of units) {
      const own = finished.filter((r) => r.unit === unit)
      const usual = own.filter((r) => r.round !== SLOW_ROUND)
      const slow = own.find((r) => r.round === SLOW_ROUND)
      const mean = usual.reduce((sum, r) => sum + r.seconds, 0) / usual.length
      lines.push(`| ${unit} | ${own.length} | ${Math.max(0, ...own.map((r) => r.tests))} | ${usual.length > 0 ? mean.toFixed(1) : '-'} | ${slow ? slow.seconds.toFixed(1) : '-'} |`)
    }
  }
  if (finished.length > 0) {
    const minutes = (limit: typeof LIMIT): string => `${limit.seconds / 60} minutes or ${limit.times} times its first normal round that ended, whichever is longer`
    lines.push('', `A program is stopped after ${minutes(LIMIT)}, in the slow round after ${minutes(SLOW_LIMIT)}, and in its first round after ${FIRST_LIMIT / 60} minutes.`)
  }
  return { heading, text: lines.join('\n').trimEnd() }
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
  // Reads the result of a finished process from its output or from the report it wrote.
  read: (output: string) => Outcome
  // The failures in the output of a process that was stopped.
  readCut: (output: string) => string[]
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
  // The verbose reporter prints a failure at once, so it is there when the time is up in the middle of a file.
  for (const [parent, files] of vitest) {
    const json = join(dir, `vitest-${units.length}.json`)
    units.push({
      name: files.length === 1 ? files[0]! : `${files.length} files in ${parent}`,
      cwd: join(ROOT, parent),
      command: join(ROOT, parent, 'node_modules/.bin/vitest'),
      args: ['run', ...files.map((f) => parent === '.' ? f : f.slice(parent.length + 1)), '--reporter=verbose', '--reporter=json', `--outputFile.json=${json}`],
      read: () => {
        if (!existsSync(json))
          return { tests: 0, failed: [], empty: [] }
        const text = readFileSync(json, 'utf8')
        // The next round must not read this one's.
        rmSync(json)
        return readVitestReport(text, ROOT, files)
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
        units.push({ name, cwd: join(ROOT, crate), command: program, args: [], env: { CARGO_MANIFEST_DIR: join(ROOT, crate) }, read: (output) => readRustOutput(output, name), readCut: (output) => readCutRustOutput(output, name) })
      }
    }
  }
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

async function run(targets: string[], dir: string, deadline: number): Promise<{ heading: string, text: string }> {
  const units = await build(targets, dir, deadline)
  if (!units)
    return { heading: 'Repeated tests: nothing was measured, because the time was up before the build ended', text: '' }
  const results: Result[] = []
  const slowness: string[] = []

  for (let round = 1; round <= ROUNDS; round++) {
    const slow = round === SLOW_ROUND
    const usualBuffer = readFileSync(SOCKET_BUFFER, 'utf8').trim()
    try {
      if (slow) {
        setSocketBuffer(SLOW_SOCKET_BUFFER)
        const real = realSocketBuffer()
        if (real !== SLOW_SOCKET_BUFFER)
          throw new Error(`the slow round has socket buffers of ${real} bytes instead of ${SLOW_SOCKET_BUFFER}`)
        slowness.push(`socket buffer (SO_SNDBUF of a new Unix socket): ${real} bytes, usually ${usualBuffer}`)
        console.log(slowness[0])
      }
      for (const [index, unit] of units.entries()) {
        if (Date.now() >= deadline)
          break
        const log = join(dir, `round-${round}-${index}.log`)
        const group = join(dir, `round-${round}-${index}.cgroup`)
        const limit = limitFor(results.filter((r) => r.unit === unit.name), slow)
        const end = Math.min(deadline, Date.now() + limit * 1000)
        const { code, stopped, seconds } = await execute(grouped(unit, group, slow), log, end, group)
        const cut = stopped && end === deadline
        const hung = stopped && !cut
        if (!stopped && !existsSync(group)) {
          console.log(tail(log))
          throw new Error('could not start the tests in a cgroup of their own')
        }
        const output = readFileSync(log, 'utf8')
        const outcome = stopped ? { tests: 0, failed: unit.readCut(output), empty: [] } : unit.read(output)
        const result: Result = { unit: unit.name, round, seconds, cut, hung, ...outcome }
        if (hung && !result.failed.some((name) => name.endsWith(': did not end')))
          result.failed.push(`${unit.name}: did not end`)
        if (code === 0 && !stopped && outcome.tests === 0 && outcome.failed.length === 0 && outcome.empty.length === 0)
          throw new Error(`${unit.name} ended without an error but left no result`)
        // The shell in the cgroup turns a signal into an exit code above 128.
        if (!stopped && (code === null || code > 128 || (code !== 0 && result.failed.length === 0 && result.empty.length === 0)))
          result.failed.push(`${unit.name}: ended with ${code !== null && code > 128 ? `signal ${code - 128}` : `exit code ${code}`}`)
        results.push(result)
        const ending = cut ? 'stopped, the time is up' : hung ? `stopped, it took too long, ${result.failed.length} failed` : `${result.tests} tests, ${result.failed.length} failed`
        console.log(`round ${roundName(round)}: ${unit.name}: ${ending}, ${seconds.toFixed(1)} s`)
        // The time can be up before the cgroup is there and its limit is known.
        if (slow && (!cut || (existsSync(group) && hasCpuLimit(readFileSync(group, 'utf8'))))) {
          slowness.push(`${unit.name}: ${readCpuStat(readFileSync(group, 'utf8'))}`)
          console.log(`  ${slowness.at(-1)}`)
        }
        if (cut || result.failed.length > 0)
          console.log(`::group::Output of round ${roundName(round)}: ${unit.name}\n${tail(log)}\n::endgroup::`)
      }
    } finally {
      if (slow)
        setSocketBuffer(Number(usualBuffer))
    }
  }

  const { heading, text } = report(units.map((u) => u.name), results)
  return { heading, text: slowness.length > 0 ? [text, '', 'The slow round:', '', ...block(slowness)].join('\n') : text }
}

if (import.meta.main) {
  const [command, first, second, third] = process.argv.slice(2)
  if (command === 'select' && first && second && third) {
    mkdirSync(third)
    const selection = selectTests(ROOT, first, second)
    const count = Object.keys(selection.chosen).length
    writeFileSync(join(third, 'selection.json'), JSON.stringify({ started: Date.now(), selection }))
    const text = describeSelection(selection)
    if (count > 0) {
      // With tests to run, `run` prints the summary.
      console.log(text)
    } else if (selection.unmatched.length > 0) {
      print(`### Repeated tests: broken, a test file changed but no test was found\n\n${text}`)
      process.exitCode = 1
    } else {
      print(`### Repeated tests: this PR adds or changes no test\n\n${text}`)
    }
    const output = process.env['GITHUB_OUTPUT']
    if (output)
      appendFileSync(output, `chosen=${count}\n`)
  } else if (command === 'run' && first && Number(second) > 0) {
    const { started, selection } = JSON.parse(readFileSync(join(first, 'selection.json'), 'utf8')) as { started: number, selection: Selection }
    try {
      const { heading, text } = await run(Object.keys(selection.chosen), resolve(first), started + Number(second) * 60_000)
      print([`### ${heading}`, describeSelection(selection), text].join('\n\n').trimEnd())
    } catch (error) {
      print(`### Repeated tests: broken: ${(error as Error).message}\n\n${describeSelection(selection)}`)
      process.exitCode = 1
    }
  } else {
    console.error('usage: repeat-tests.ts select <base commit> <head commit> <new directory> | run <same directory> <minutes since select>')
    process.exit(1)
  }
}
