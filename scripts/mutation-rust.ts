#!/usr/bin/env node
/* eslint-disable no-console */
// Changes the Rust lines a PR adds or changes, one at a time, and lists the
// changes no test notices. Report only: exits 1 only when something is broken,
// not when the time is up. .github/workflows/mutation.yml runs these one after
// the other, `run` in several jobs at once:
//
// node scripts/mutation-rust.ts select <new directory> <base commit>
// node scripts/mutation-rust.ts plan <same directory>
// node scripts/mutation-rust.ts run <directory with plan.json> <job, from 1> <deadline, in seconds since 1970>
// node scripts/mutation-rust.ts join <directory with plan.json and the results of the jobs>
//
// Cargo starts it too, with `program`, for each test program.

import { execFileSync, spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { appendFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { constants } from 'node:os'
import { join, resolve } from 'node:path'
import process from 'node:process'
import { setTimeout as sleep } from 'node:timers/promises'
import { stripVTControlCharacters } from 'node:util'

// The crates it checks, with the seconds one change takes on a standard runner. They only decide the number of jobs.
export const PARTS: Record<string, number> = { wire: 5, pool: 60, core: 60, server: 30, sqlite: 60, storage: 40 }
const MAX_JOBS = 6
// What one of them can spend on changes, of the 39 minutes the workflow gives it.
const SECONDS_PER_JOB = 30 * 60
// What each test program may take, in MB. A standard runner has 16 GB, which one change without an end can use up.
const MEMORY_CAP = 8 * 1024
// Declared as modules that only tests and benches compile, which the files themselves do not show.
const TEST_FILES = ['crates/core/src/testing.rs', 'crates/core/src/testval.rs', 'crates/core/src/v8/testsupport.rs', 'crates/core/src/v8/visible.rs', 'crates/server/src/database_in_sandbox.rs', 'crates/storage/src/faults.rs']
const ROOT = resolve(import.meta.dirname, '..')

export const DIFF_ARGS = [
  '-c',
  'core.quotePath=off',
  'diff',
  '--no-ext-diff',
  '--no-textconv',
  '--no-color',
  '--src-prefix=a/',
  '--dst-prefix=b/',
  '--unified=0',
  '--inter-hunk-context=0',
  '--find-renames',
]

export interface AddedLines {
  // Line numbers in the new file, ascending.
  lines: number[]
  // Those of `lines` that were removed elsewhere in the same diff.
  moved: Set<number>
}

interface Hunk { file: AddedLines | undefined, start: number, removed: string[], added: string[] }

// The added lines per file of a `git diff` made with `DIFF_ARGS`. A name git had to
// quote stays escaped, so exactly those names contain a backslash.
export function parseDiff(diff: string): Map<string, AddedLines> {
  const files = new Map<string, AddedLines>()
  const hunks: Hunk[] = []
  const input = diff.split('\n')
  let file: AddedLines | undefined
  let fromTests = false
  // The hunk header gives the number of lines, so code that looks like a header is not taken for one.
  const take = (i: number, count: number, sign: string): string[] => {
    const lines = input.slice(i, i + count)
    if (lines.length !== count || !lines.every((l) => l.startsWith(sign)))
      throw new Error('cannot read the output of git diff')
    return lines.map((l) => l.slice(1))
  }
  for (let i = 0; i < input.length; i++) {
    const line = input[i]!
    if (line.startsWith('diff --git ')) {
      file = undefined
    } else if (line.startsWith('--- ')) {
      fromTests = /[/._](?:tests?\/|tests?\.\w+"?\t?$)/.test(line)
    } else if (line.startsWith('+++ ') && line !== '+++ /dev/null') {
      // After a name with a space git puts a tab.
      const path = /^\+\+\+ (?:"b\/(.+)"|b\/([^\t]+)\t?)$/.exec(line)
      if (!path)
        throw new Error(`cannot read the file name in: ${line}`)
      file = { lines: [], moved: new Set() }
      files.set((path[1] ?? path[2])!, file)
    } else if (line.startsWith('@@ ')) {
      const header = /^@@ -\d+(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(line)
      if (!header)
        throw new Error(`cannot read the position in: ${line}`)
      const removed = take(i + 1, Number(header[1] ?? 1), '-')
      i += removed.length
      if (input[i + 1]?.startsWith('\\'))
        i++
      const added = take(i + 1, Number(header[3] ?? 1), '+')
      i += added.length
      const start = Number(header[2])
      added.forEach((_, n) => file?.lines.push(start + n))
      // A line that only a test had is new in the product.
      hunks.push({ file, start, removed: fromTests ? removed.map(() => '') : removed, added })
    }
  }
  markMoved(hunks)
  return files
}

// Lines such as `}`, `} else {` or `Ok(())` appear everywhere, so alone they do not show a move.
const isTelling = (text: string): boolean => /\w/.test(text.replace(/\b(?:else|return|break|continue|true|false|None|Ok|try|finally|null|undefined)\b/g, ''))

// Pairs added lines with equal removed ones apart from indentation, longest runs first, each removed line once.
// `git diff --color-moved` cannot do this: it leaves out short runs or marks every copy.
function markMoved(hunks: Hunk[]): void {
  // An `undefined` between two hunks keeps a run from crossing them.
  const removed = hunks.flatMap((hunk) => [...hunk.removed.map((l, n) => ({ hunk, text: l.trim(), used: false, line: n })), undefined])
  const added = hunks.flatMap((hunk) => [...hunk.added.map((l, n) => ({ hunk, text: l.trim(), used: false, line: hunk.start + n })), undefined])
  const same = (a: number, r: number): boolean => added[a] !== undefined && added[a].text === removed[r]?.text

  const places = new Map<string, number[]>()
  for (const [r, line] of removed.entries()) {
    if (!line || !isTelling(line.text))
      continue
    const own = places.get(line.text) ?? []
    // Every pair is looked at, so of a line that is there very often only the first count. The others stay unexplained.
    if (own.length < 50)
      places.set(line.text, [...own, r])
  }
  const runs: { a: number, r: number, length: number }[] = []
  for (const [i, line] of added.entries()) {
    for (const place of (line && places.get(line.text)) ?? []) {
      let [a, r] = [i, place]
      while (same(a - 1, r - 1) && (a === i || !isTelling(added[a]!.text)))
        [a, r] = [a - 1, r - 1]
      // Already found from an earlier line of the same run.
      if (a !== i && isTelling(added[a]!.text))
        continue
      let length = i - a
      while (same(a + length, r + length))
        length++
      runs.push({ a, r, length })
    }
  }
  const moves: { to: NonNullable<typeof added[number]>, from: NonNullable<typeof removed[number]> }[][] = []
  for (const { a, r, length } of runs.sort((x, y) => y.length - x.length)) {
    const pairs = Array.from({ length }, (_, n) => ({ to: added[a + n]!, from: removed[r + n]! })).filter(({ to, from }) => !to.used && !from.used)
    if (!pairs.some(({ to }) => isTelling(to.text)))
      continue
    // Two edits can swap `a < b` and `a <= b`, so between two places that both replace lines it is not clear whether code moved.
    const { to: { hunk }, from: { hunk: origin } } = pairs[0]!
    // The same goes for a short match between a line that was replaced and one that was deleted elsewhere.
    if (hunk !== origin && hunk.removed.length > 0 && (origin.added.length > 0 || pairs.filter(({ to }) => isTelling(to.text)).length < 3))
      continue
    for (const { to, from } of pairs)
      to.used = from.used = true
    moves.push(pairs)
  }
  for (const pairs of moves) {
    // Inside one hunk the same swap shows as two matches that cross.
    const { to, from } = pairs[0]!
    if (to.hunk === from.hunk && moves.some(([other]) => other!.to.hunk === to.hunk && other!.from.hunk === to.hunk && (other!.to.line - to.line) * (other!.from.line - from.line) < 0))
      continue
    for (const { to } of pairs)
      to.hunk.file?.moved.add(to.line)
  }
}

// Line comments, the start of a block comment, strings and character literals.
const OPAQUE = /\/\/[^\n]*|\/\*|\b[bc]?r(#*)"[\s\S]*?"\1|"(?:\\[\s\S]|[^"\\])*"|'(?:\\.[^']*|[^\\'\n])'/gu
const ATTRIBUTES = /(?:#\[(?:[^[\]]|\[[^[\]]*\])*\]\s*)+/g
const TEST_ATTRIBUTE = /#\[\s*(?:(?:\w+::)*test\s*[\](]|cfg\(\s*test\s*,?\s*\))/
// Items and `let` can have a comma outside brackets, as in `<A, B>`. Behind anything else, such as a field, a comma ends it.
const KEEPS_COMMAS = /^(?:pub\b(?:\([^)]*\))?\s*)?(?:(?:async|const|enum|extern|fn|impl|let|mod|static|struct|trait|type|union|unsafe|use)\b|[\w:]+!)/
// After a `}`, these show that the same statement goes on.
const GOES_ON = /\s*(?:(?:as|else|in)\b|&&|[=|.?;,])/y

// Blanks what `OPAQUE` finds, because brackets inside do not count, or of that only the comments. Everything keeps its place.
// Rust's block comments nest.
function blankOpaque(code: string, onlyComments = false): string {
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
    const text = code.slice(match.index, end)
    out += onlyComments && !/^\/[/*]/.test(text) ? text : text.replace(/[^\n]/g, ' ')
  }
  return out + code.slice(end)
}

// `#[test]`, `#[tokio::test]`, `#[cfg(test)]` and `#[cfg(all(test, …))]`, but neither `not(test)` nor `any(test, unix)`.
function isTestOnly(attributes: string): boolean {
  // Resolves the predicates from the inside out: an `all` with `test` in it and an `any` of nothing else are `test`, any other group is not.
  let [text, last] = [attributes, '']
  while (text !== last) {
    last = text
    text = text.replace(/\b(all|any|not)\s*\(([^()]*)\)/g, (_, group, list) => (group === 'all' && /(?:^|,)\s*test\s*(?:,|$)/.test(list)) || (group === 'any' && /^\s*test\s*(?:,\s*test\s*)*,?\s*$/.test(list)) ? 'test' : 'other')
  }
  return TEST_ATTRIBUTE.test(text)
}

// Line numbers of the code (items, statements, blocks, fields, …) that only exists in tests, at any depth.
export function testLines(source: string[]): Set<number> {
  // These features are only on for tests and benches.
  const code = blankOpaque(source.join('\n').replace(/\bfeature\s*=\s*"(?:test-support|faults)"/g, (text) => `test${text.replace(/[^\n]/g, '')}`))
  const lineAt = (index: number): number => code.slice(0, index).split('\n').length
  const inside = new Set<number>()
  let end = 0
  for (const { 0: attributes, index } of code.matchAll(ATTRIBUTES)) {
    if (index < end || !isTestOnly(attributes))
      continue
    const start = index + attributes.length
    const commaEnds = !KEEPS_COMMAS.test(code.slice(start, start + 200))
    // It ends at its `;` or `,`, at the brace that closes its body, or before the bracket that closes the code around it.
    let depth = 0
    for (end = start; end < code.length; end++) {
      const c = code[end]!
      if ('([{'.includes(c))
        depth++
      else if (')]}'.includes(c))
        depth--
      if (depth < 0) {
        end = start + code.slice(start, end).trimEnd().length - 1
        break
      }
      GOES_ON.lastIndex = end + 1
      if (depth === 0 && (c === ';' || (c === ',' && commaEnds) || (c === '}' && !GOES_ON.test(code))))
        break
    }
    for (let n = lineAt(index), last = lineAt(end); n <= last; n++)
      inside.add(n)
  }
  return inside
}

export interface Selection {
  // The lines a change may touch, as a diff for `cargo mutants --in-diff`: product lines and the comments between them, paths relative to `crates/`.
  diff: string
  // Number of product lines in `diff`, without comments and blank lines.
  count: number
  // One entry per file and reason.
  skipped: string[]
}

export function selectLines(files: Map<string, AddedLines>, read: (path: string) => string): Selection {
  const out: string[] = []
  const skipped: string[] = []
  let count = 0
  for (const [path, { lines, moved }] of files) {
    if (lines.length === 0)
      continue
    const skip = (n: number, reason: string): void => {
      if (n > 0)
        skipped.push(`${path}: ${n} ${n === 1 ? 'line' : 'lines'}, ${reason}`)
    }
    const [top, part, dir] = path.split('/')
    if (top !== 'crates' || !(part! in PARTS)) {
      skip(lines.length, 'in a part this check leaves out')
      continue
    }
    if (dir !== 'src' || /\/tests?(?:\/|\.rs$)|_tests?\.rs$/.test(path) || TEST_FILES.includes(path)) {
      skip(lines.length, 'tests or other code outside the product')
      continue
    }
    if (!path.endsWith('.rs')) {
      skip(lines.length, 'not Rust')
      continue
    }
    if (path.includes('\\'))
      throw new Error(`cannot check a file with this name: ${path}`)
    const source = read(path).split('\n')
    if (source.slice(0, 5).some((l) => l.includes('@generated'))) {
      skip(lines.length, 'generated')
      continue
    }

    const tests = testLines(source)
    const code = blankOpaque(source.join('\n'), true).split('\n')
    const skips = { tests: 0, comments: 0, moved: 0 }
    const hunks: { start: number, text: string[] }[] = []
    for (const n of lines) {
      const text = source[n - 1]!
      if (tests.has(n)) {
        skips.tests++
        continue
      }
      if (code[n - 1]!.trim() === '') {
        skips.comments++
      } else if (moved.has(n)) {
        skips.moved++
        continue
      }
      const last = hunks.at(-1)
      if (last && last.start + last.text.length === n)
        last.text.push(text)
      else
        hunks.push({ start: n, text: [text] })
    }
    skip(skips.tests, 'tests')
    skip(skips.comments, 'comments or blank')
    skip(skips.moved, 'moved')
    const product = lines.length - skips.tests - skips.comments - skips.moved
    if (product === 0)
      continue
    count += product

    const name = path.slice('crates/'.length)
    // Like git: without the tab, cargo-mutants ends the name at its first space.
    const tab = name.includes(' ') ? '\t' : ''
    out.push(`--- a/${name}${tab}`, `+++ b/${name}${tab}`)
    let inserted = 0
    for (const { start, text } of hunks) {
      out.push([`@@ -${start - 1 - inserted},0 +${start},${text.length} @@`, ...text.map((l) => `+${l}`)].join('\n'))
      inserted += text.length
    }
  }
  return { diff: out.length > 0 ? `${out.join('\n')}\n` : '', count, skipped }
}

// The parts of cargo-mutants' JSON this script reads.
export interface Mutant {
  name: string
  file: string
  genre: string
  replacement: string
  // Lines and columns start at 1, columns count characters.
  span: { start: Position, end: Position }
}
interface Position { line: number, column: number }
// `phase_results` holds how many seconds each step took.
interface Outcome { scenario: 'Baseline' | { Mutant: { name: string } }, summary: string, phase_results: { phase: string, duration: number }[] }

// `--in-diff` also picks a change that only overlaps the diff, such as replacing a
// whole function because one of its lines is new. Those reach into lines the PR left alone.
export function splitByDiff(mutants: Mutant[], diff: string): { inside: Mutant[], reaching: Mutant[] } {
  const allowed = new Set<string>()
  let file = ''
  for (const line of diff.split('\n')) {
    const hunk = /^@@ -\d+,0 \+(\d+),(\d+) @@$/.exec(line)
    if (line.startsWith('+++ b/')) {
      file = line.slice('+++ b/'.length).replace('\t', '')
    } else if (hunk) {
      for (let i = 0; i < Number(hunk[2]); i++)
        allowed.add(`${file}:${Number(hunk[1]) + i}`)
    }
  }
  const inside: Mutant[] = []
  const reaching: Mutant[] = []
  for (const mutant of mutants) {
    let ok = true
    for (let n = mutant.span.start.line; n <= mutant.span.end.line; n++)
      ok &&= allowed.has(`${mutant.file}:${n}`)
    ;(ok ? inside : reaching).push(mutant)
  }
  return { inside, reaching }
}

// `ERR_ABORTED`, `ENOENT`, `E2BIG`
const CODE_TEXT = /\b(?:E[A-Z\d]{2,}|[A-Z][A-Z\d]*_[A-Z\d_]+)\b/
const CODE_CHARACTER = /[A-Z\d_]/

const span = ({ start, end }: Mutant['span']): string => `${start.line}:${start.column}-${end.line}:${end.column}`

// Where a source file, named as in `Mutant`, holds text that only people can read. cargo-mutants changes no texts, only
// what functions return, so this finds functions that return one fixed text and are used for nothing but a value in a
// message to stderr. Anything else that names the function, also a test, rules it out, and so does all that is unclear.
export function messageTexts(name: string, source: string): Set<string> {
  const found = new Set<string>()
  const code = blankOpaque(source)
  // Through these, code in another file can use a private function, or `eprintln` can be something else.
  if (/\bmod\s[^;{]*;|\binclude\b|\bmacro_rules\b|\beprintln\b(?!!)/.test(code))
    return found

  // How often each function is used in a message.
  const uses = new Map<string, number>()
  const log = name.startsWith('core/') ? 'crate::log' : 'iso4_core::log'
  for (const call of code.matchAll(new RegExp(`(?<=(?:^|[{};]|=>)\\s*)(?:${log}|(?:std::)?eprintln)!\\s*\\(`, 'g'))) {
    const args: string[] = []
    let start = call.index + call[0].length
    for (let [i, depth] = [start, 0]; i < code.length && depth >= 0; i++) {
      if ('([{'.includes(code[i]!))
        depth++
      else if (')]}'.includes(code[i]!))
        depth--
      if (depth < 0 || (depth === 0 && code[i] === ',')) {
        args.push(source.slice(start, i).trim())
        start = i + 1
      }
    }
    if (args.at(-1) === '')
      args.pop()
    const [format, ...values] = args
    // The text around each value. With an escape or any other placeholder it is not clear what stands there.
    const around = /^"([^"\\]*)"$/.exec(format ?? '')?.[1]!.split('{}')
    if (around?.length !== values.length + 1 || around.some((text) => /[{}]/.test(text)))
      continue
    for (const [i, value] of values.entries()) {
      const [before, after] = [around[i]!, around[i + 1]!]
      const besideValue = (before === '' && i > 0) || (after === '' && i < values.length - 1)
      const used = /^(\w+)\(\)$/.exec(value)?.[1]
      // Next to a character of a code or another value, the text may be a part of a code.
      if (used && !besideValue && !CODE_CHARACTER.test(before.slice(-1) + after.slice(0, 1)))
        uses.set(used, (uses.get(used) ?? 0) + 1)
    }
  }

  const position = (offset: number): Position => {
    const lines = source.slice(0, offset).split('\n')
    return { line: lines.length, column: [...lines.at(-1)!].length + 1 }
  }
  for (const { 0: head, 1: called, 2: body, index } of code.matchAll(/\bfn\s+(\w+)\s*\(\s*\)\s*->\s*&\s*'static\s+str\s*\{(\s*)\}/g)) {
    const before = code.slice(0, index)
    // At the top level of the file and with nothing in front, such as `pub` or an attribute.
    if (!/(?:^|[;}])\s*$/.test(before) || before.split('{').length !== before.split('}').length)
      continue
    const end = index + head.length - 1
    const start = end - body!.length
    const text = source.slice(start, end)
    // A single word may be a name that code looks for.
    if (!/^\s*"[^"\\]*[^"\\\s]\s+[^"\\\s][^"\\]*"\s*$/.test(text) || CODE_TEXT.test(text))
      continue
    if (uses.has(called!) && code.match(new RegExp(`\\b${called}\\b`, 'g'))!.length === uses.get(called!)! + 1)
      found.add(span({ start: position(start + text.length - text.trimStart().length), end: position(start + text.trimEnd().length) }))
  }
  return found
}

const NOTICED = 'noticed by a test'
const NOT_NOTICED = 'not noticed'
const NOT_RUN = 'not run'
const UNVIABLE = 'does not build'
const TIMEOUT = 'out of time'
const OUT_OF_MEMORY = 'out of memory'
const RESULTS: Record<string, string> = {
  CaughtMutant: NOTICED,
  MissedMutant: NOT_NOTICED,
  Unviable: UNVIABLE,
  Timeout: TIMEOUT,
  // Not a result of cargo-mutants, which takes it for a failed test.
  OutOfMemory: OUT_OF_MEMORY,
}

export interface Change {
  name: string
  // The crate it is in, without `iso4-`.
  part: string
  // Changes only message text, so it is counted and listed apart.
  message: boolean
  // Picks only this change, for `--shard`: its place among all changes cargo-mutants can make in the crate, from 0, and
  // their number. `--re` cannot pick one, because it does not leave out deleted struct fields.
  shard: string
  // The job that tries it, from 1.
  job: number
}

export interface Plan {
  // What `select` and `plan` found, for the summary.
  text: string
  // Number of jobs.
  jobs: number
  // The other crates whose tests are built with each crate.
  others: Record<string, string[]>
  // In the order they run.
  changes: Change[]
}

// What one job leaves behind.
export interface JobResult {
  // The keys of `RESULTS`, by name of the change. One that was not tried to the end is missing.
  results: Record<string, string>
  // Whether the time was up.
  stopped: boolean
  // Whether that was in a run of the tests without any change.
  unchanged?: boolean
  // Why the job broke.
  broken?: string
}

// Puts the changes in a random order that is always the same for the same changes, and deals them to as many jobs as
// they need. A job stops when its time is up, so what ran is a fair sample.
export function deal(changes: Omit<Change, 'job'>[]): { jobs: number, changes: Change[] } {
  const seconds = changes.reduce((sum, { part }) => sum + PARTS[part]!, 0)
  const jobs = Math.min(MAX_JOBS, Math.ceil(seconds / SECONDS_PER_JOB))
  const place = ({ name }: { name: string }): string => createHash('sha256').update(`iso4 ${name}`).digest('hex')
  const sorted = changes.map((change) => ({ change, key: place(change) })).sort((a, b) => a.key < b.key ? -1 : 1)
  return { jobs, changes: sorted.map(({ change }, i) => ({ ...change, job: i % jobs + 1 })) }
}

// The names of changes by result.
type Results = Map<string, string[]>

function lists(from: Results, results: Iterable<string>): string[] {
  return [...results].flatMap((result) => {
    const names = from.get(result)!
    return names.length > 0 ? ['', `**${result}**`, '', '```text', ...names, '```'] : []
  })
}
const messageHeading = ['', '##### Changes only to message text', '', 'Fixed text written straight to stderr. It is not in the counts and lists above, error messages are.']
const hasAny = (from: Results): boolean => [...from.values()].some((names) => names.length > 0)

// The counts, and the names behind the results in `listed`. Changes only to message text have counts and lists of
// their own. There every result is listed, so that a change set apart by mistake can be found.
function resultLines(groups: Results, messages: Results, listed: string[]): string[] {
  const table = (from: Results): string[] => ['| result | changes |', '| --- | ---: |', ...[...from].map(([result, names]) => `| ${result} | ${names.length} |`)]
  const lines = [...table(groups), ...lists(groups, listed)]
  if (hasAny(messages))
    lines.push(...messageHeading, '', ...table(messages), ...lists(messages, messages.keys()))
  return lines
}

const TITLE = 'Rust'

// Joins what the jobs left behind, `undefined` for one that left nothing.
export function joinJobs({ text, jobs, others, changes }: Plan, left: (JobResult | undefined)[]): { text: string, broken: boolean } {
  const problems: string[] = []
  const stops: string[] = []
  const results = new Map<string, string>()
  for (let job = 1; job <= jobs; job++) {
    const own = new Set(changes.filter((c) => c.job === job).map((c) => c.name))
    const result = left[job - 1]
    if (!result) {
      problems.push(`Part ${job} of ${jobs} is missing: its first step failed, its job was cancelled or took too long, its machine was lost or the upload failed. Its ${own.size} changes count as not run.`)
      continue
    }
    const known = Object.entries(result.results).filter(([name, summary]) => own.has(name) && Object.hasOwn(RESULTS, summary))
    known.forEach(([name, summary]) => results.set(name, summary))
    if (result.broken !== undefined)
      problems.push(`Part ${job} of ${jobs} broke: ${result.broken}`)
    else if (known.length !== Object.keys(result.results).length)
      problems.push(`Part ${job} of ${jobs} broke: it has results that do not belong to it`)
    else if (known.length < own.size && !result.stopped)
      problems.push(`Part ${job} of ${jobs} broke: it ended by itself but ${own.size - known.length} changes have no result`)
    if (known.length < own.size && result.stopped)
      stops.push(`Part ${job} of ${jobs}: the time was up after ${known.length} of ${own.size} changes${result.unchanged ? ', in a run of the tests without any change' : ''}.`)
  }

  const emptyGroups = (): Results => new Map([NOTICED, NOT_NOTICED, NOT_RUN, UNVIABLE, TIMEOUT, OUT_OF_MEMORY].map((r) => [r, []]))
  const [groups, messages] = [emptyGroups(), emptyGroups()]
  for (const { name, message } of [...changes].sort((a, b) => a.name.localeCompare(b.name, 'en', { numeric: true })))
    (message ? messages : groups).get(RESULTS[results.get(name) ?? ''] ?? NOT_RUN)!.push(`crates/${name}`)

  const complete = results.size === changes.length
  const suites = [...new Set(changes.map((c) => c.part))].sort().map((part) => `- \`crates/${part}\`: ${others[part]!.map((name) => `\`${name}\``).join(', ') || 'no other crate uses it'}`)
  const nothing = problems.length === 0 ? 'Nothing was measured, because the time was up before any change had a result.' : ''
  const sample = results.size > 0 ? 'The changes run in a random order with a fixed seed, so those that were tried are a sample of all.' : nothing
  const lines = [
    complete ? problems.length > 0 ? `### ${TITLE}: broken: ${problems[0]}` : `### ${TITLE}: complete, changes no test notices` : `### ${TITLE}: incomplete: ${results.size} of ${changes.length} tried${problems.length > 0 ? ', broken' : ''}`,
    '',
    ...complete ? [] : [`Incomplete does not count as passed. ${sample}`.trim(), ''],
    ...problems.length + stops.length > 0 ? [...[...problems, ...stops].map((p) => `- ${p}`), ''] : [],
    text,
    '',
    // Up here, because it is about both sections.
    '"Not noticed" means the tests ran and passed with the change, though this tool cannot tell whether any of them reaches the line, while "not run" means the change was never tried to the end.',
    '',
    `"Out of time" and "out of memory" do not count as noticed, because the tests were stopped. Each test program may take ${MEMORY_CAP} MB.`,
    '',
    'The tests of the crate itself run first and end at the first one that fails. Only a change they do not notice also runs against the tests of the crates that use it:',
    '',
    ...suites,
    '',
    ...resultLines(groups, messages, [NOT_NOTICED, NOT_RUN, TIMEOUT, OUT_OF_MEMORY]),
  ]
  return { text: lines.join('\n'), broken: problems.length > 0 }
}

// To the log and, in CI, to the job summary.
export function print(markdown: string): void {
  console.log(markdown)
  const summary = process.env['GITHUB_STEP_SUMMARY']
  if (summary)
    appendFileSync(summary, `${markdown}\n\n`)
}

const readJson = <T>(path: string): T => JSON.parse(readFileSync(path, 'utf8')) as T

function output(line: string): void {
  const file = process.env['GITHUB_OUTPUT']
  if (file)
    appendFileSync(file, `${line}\n`)
}

const unmeasured = (why: string, text: string): string => `### ${TITLE}: complete, nothing was measured, because ${why}\n\n${text}`

function readJobResult(path: string): JobResult {
  try {
    const { results, stopped, unchanged, broken } = readJson<JobResult>(path)
    if (typeof results === 'object' && !Array.isArray(results) && Object.values(results).every((r) => typeof r === 'string') && typeof stopped === 'boolean' && ['undefined', 'string'].includes(typeof broken))
      return { results, stopped, ...unchanged === true ? { unchanged } : {}, ...broken === undefined ? {} : { broken } }
  } catch {}
  return { results: {}, stopped: false, broken: 'its results cannot be read' }
}

function select(dir: string, base: string): void {
  const parts = Object.keys(PARTS)
  mkdirSync(dir)
  const git = execFileSync('git', [...DIFF_ARGS, base, '--', '*.rs', ...parts.map((p) => `crates/${p}/src`)], { cwd: ROOT, maxBuffer: 1024 ** 3 })
  const { diff, count, skipped } = selectLines(parseDiff(git.toString()), (p) => readFileSync(join(ROOT, p), 'utf8'))
  writeFileSync(join(dir, 'product.diff'), diff)

  const missing = parts.filter((p) => !existsSync(join(ROOT, 'crates', p, 'Cargo.toml')))
  const lines = [
    `Report only. Checks the lines this PR adds or changes in ${parts.map((p) => `\`crates/${p}\``).join(', ')}.`,
    '',
    count > 0 ? `Product lines to check: ${count}.` : 'No product lines to check in this PR.',
  ]
  if (missing.length > 0)
    lines.push('', `Not in this checkout: ${missing.map((p) => `\`crates/${p}\``).join(', ')}.`)
  if (skipped.length > 0)
    lines.push('', 'Skipped:', '', '```text', ...skipped, '```', '', 'Only clear moves are skipped as moved. Where a line may have been moved or edited, it is checked.')
  const text = lines.join('\n')
  writeFileSync(join(dir, 'selection.json'), JSON.stringify({ text }))
  // With product lines, `join` prints it below its first line.
  if (count > 0)
    console.log(text)
  else
    print(unmeasured('this PR has no product lines to check', text))
  output(`product_lines=${count}`)
}

// The crates of this workspace whose tests are built with each crate, directly or through others.
export function dependents(metadata: string): Map<string, string[]> {
  const { packages } = JSON.parse(metadata) as { packages: { name: string, dependencies: { name: string, path?: string | null, kind: string | null }[] }[] }
  const uses = (name: string, dev: boolean): string[] => packages.find((p) => p.name === name)?.dependencies.filter((d) => d.path && (dev || d.kind !== 'dev')).map((d) => d.name) ?? []
  const built = new Map(packages.map(({ name }) => {
    // Cargo builds the dev-dependencies of the crate it tests, but not those of the crates below. A set also visits what is added on the way.
    const below = new Set(uses(name, true))
    for (const other of below)
      uses(other, false).forEach((d) => below.add(d))
    return [name, below]
  }))
  return new Map(packages.map(({ name }) => [name, packages.filter((p) => p.name !== name && built.get(p.name)!.has(name)).map((p) => p.name)]))
}

function plan(dir: string): void {
  let { text } = readJson<{ text: string }>(join(dir, 'selection.json'))
  const diffPath = resolve(dir, 'product.diff')
  const diff = readFileSync(diffPath, 'utf8')
  const parts = Object.keys(PARTS).filter((p) => diff.includes(`\n+++ b/${p}/`))
  const cargo = (...args: string[]): string => execFileSync('cargo', args, { cwd: join(ROOT, 'crates'), encoding: 'utf8', maxBuffer: 1024 ** 3, stdio: ['ignore', 'pipe', 'inherit'] })

  const list = (...args: string[]): Mutant[] => {
    // Prints nothing when there is nothing to change.
    const json = cargo('mutants', ...args, '--list', '--json')
    return json.trim() === '' ? [] : JSON.parse(json) as Mutant[]
  }
  const { inside, reaching } = splitByDiff(list(...parts.flatMap((p) => ['--package', `iso4-${p}`]), '--in-diff', diffPath), diff)
  if (reaching.length > 0)
    text += ['', '', 'Not made, because they reach into lines this PR does not change:', '', '```text', ...reaching.map((m) => `crates/${m.name}`), '```'].join('\n')
  if (inside.length === 0) {
    print(unmeasured('there is nothing to change inside these lines', text))
    output('jobs=[]')
    return
  }
  if (new Set(inside.map((m) => m.name)).size !== inside.length)
    throw new Error('two changes have the same name')
  const shards = new Map(parts.flatMap((p) => list('--package', `iso4-${p}`).map(({ name }, i, { length }) => [name, `${i}/${length}`])))

  const texts = new Map([...new Set(inside.map((m) => m.file))].map((file) => [file, messageTexts(file, readFileSync(join(ROOT, 'crates', file), 'utf8'))]))
  const isMessage = (m: Mutant): boolean => m.genre === 'FnValue' && ['""', '"xyzzy"'].includes(m.replacement) && texts.get(m.file)!.has(span(m.span))
  const { jobs, changes } = deal(inside.map((m) => ({ name: m.name, part: m.file.split('/')[0]!, message: isMessage(m), shard: shards.get(m.name)! })))
  const users = dependents(cargo('metadata', '--no-deps', '--format-version', '1'))
  const others = Object.fromEntries(parts.map((p) => [p, users.get(`iso4-${p}`) ?? []]))
  writeFileSync(join(dir, 'plan.json'), JSON.stringify({ text, jobs, others, changes } satisfies Plan))
  console.log(`${changes.length} changes in ${jobs} jobs`)
  output(`jobs=${JSON.stringify(Array.from({ length: jobs }, (_, i) => i + 1))}`)
}

// How cargo starts each test program, before the crate to leave out and the program itself.
export const RUNNER = [process.execPath, import.meta.filename, 'program']

// `stopped` when the time was up, `other` when it could not be started or something outside ended it.
const ENDS = ['passed', 'failed', 'stopped', 'other'] as const

// What a program that crashes ends with. Any other signal comes from outside.
const CRASHES = ['SIGABRT', 'SIGBUS', 'SIGFPE', 'SIGILL', 'SIGSEGV', 'SIGSYS', 'SIGTRAP']

// Whether the `status` in /proc is that of a process that has ended or that a SIGKILL, bit 8 of the signals, is ending.
export const isEnding = (status: string): boolean => /^State:\s+[XZ]|^(?:Sig|Shd)Pnd:\s+[0-9a-f]*[13579bdf][0-9a-f]{2}$/m.test(status)

// Runs one test program and returns its exit code. It ends at the first test that fails, which libtest only offers as
// an unstable option, and takes every process the tests started with it, so that none disturbs the next change. The
// tests of the crate `skip` are left out. Only the test program sees `RUSTC_BOOTSTRAP`, so what is built stays the same.
//
// Each program and all it starts get a cgroup of their own in `MEMORY_GROUP`. The kernel ends them all when they need
// more than `MEMORY_CAP` bytes, and keeps count for `readMemory`. The group is called `change-<random>` once
// `UNCHANGED_RAN` is there, before that `unchanged-<random>`. If it cannot be made or entered, cargo-mutants is ended, or it
// would take that for a failed test. At the end it holds one of `ENDS`.
async function runProgram(skip: string, command: string[]): Promise<number> {
  const { CARGO_PKG_NAME, MEMORY_GROUP, MEMORY_CAP: cap, MUTANTS, UNCHANGED_RAN } = process.env
  if (CARGO_PKG_NAME === skip)
    return 0
  // When the time is up, cargo-mutants stops the whole process group, which the program is not in. Nothing below waits
  // before the program is there, so the signal always finds it.
  let stopped = false
  let stop = (): void => {}
  process.on('SIGTERM', () => stop())
  let group: string
  try {
    group = mkdtempSync(join(MEMORY_GROUP!, existsSync(UNCHANGED_RAN!) ? 'change-' : 'unchanged-'))
    writeFileSync(join(group, 'memory.max'), cap!)
    writeFileSync(join(group, 'memory.swap.max'), '0')
    writeFileSync(join(group, 'memory.oom.group'), '1')
  } catch (error) {
    process.kill(Number(MUTANTS), 'SIGKILL')
    throw error
  }
  const enter = 'echo 0 > "$0/cgroup.procs" || { kill -KILL $MUTANTS; exit 126; }; exec "$@"'
  const child = spawn('sh', ['-c', enter, group, ...command, '-Zunstable-options', '--fail-fast'], { detached: true, env: { ...process.env, RUSTC_BOOTSTRAP: '1' }, stdio: 'inherit' })
  const endAll = (): void => {
    try {
      process.kill(-child.pid!, 'SIGKILL')
    } catch {
      // Nothing is left.
    }
  }
  stop = () => {
    if (child.exitCode !== null || child.signalCode !== null)
      return
    // What had ended before the stop, though Node has not said so yet, did not end because of it.
    stopped ||= !isEnding(readFileSync(`/proc/${child.pid}/status`, 'utf8'))
    endAll()
  }
  const [code, signal] = await once(child, 'exit') as [number | null, keyof typeof constants.signals | null]
  let end: typeof ENDS[number] = 'other'
  if (code === 0)
    end = 'passed'
  // With 126 and 127 it could not be started.
  else if (code === null ? CRASHES.includes(signal!) : code !== 126 && code !== 127)
    end = 'failed'
  else if (signal === 'SIGKILL' && stopped)
    end = 'stopped'
  mkdirSync(join(group, end))
  endAll()
  // Also what left the process group, or it would take memory next to the next program.
  writeFileSync(join(group, 'cgroup.kill'), '1')
  return code ?? 128 + constants.signals[signal!]
}

// What is known about one test program and all it started.
export interface Program {
  // Whether the kernel ended something in it because of its memory. Missing when that cannot be read.
  killed?: boolean
  // How it ended. Missing when its runner was lost.
  end?: typeof ENDS[number]
}

// Ends what is left in the group of one call and reads how its programs ended. When it cannot be sure that all of them
// did, there is one more, of which nothing is known.
export async function readMemory(group: string): Promise<{ unchanged: Program[], change: Program[] }> {
  const done = (step: () => void): boolean => {
    try {
      step()
      return true
    } catch {
      return false
    }
  }
  const read = (path: string): string => {
    try {
      return readFileSync(path, 'utf8')
    } catch {
      return ''
    }
  }
  const programs = (run: string): Program[] => readdirSync(group).filter((name) => name.startsWith(`${run}-`)).map((name) => {
    const end = ENDS.find((e) => existsSync(join(group, name, e)))
    const kills = /^oom_kill (\d+)$/m.exec(read(join(group, name, 'memory.events')))?.[1]
    return { ...kills === undefined ? {} : { killed: Number(kills) > 0 }, ...end ? { end } : {} }
  })
  const all = (): { unchanged: Program[], change: Program[] } => ({ unchanged: programs('unchanged'), change: programs('change') })
  const marked = ({ unchanged, change }: ReturnType<typeof all>): boolean => [...unchanged, ...change].every((p) => p.end)
  for (let i = 0; ; i++) {
    let ended = false
    // At a stop the runners end their programs themselves and say so. What takes longer than 3 seconds is ended here.
    if (i >= 30 || marked(all())) {
      // What enters from now on stands still. Both each time, because one may have come in late.
      const frozen = done(() => writeFileSync(join(group, 'cgroup.freeze'), '1'))
      const killed = done(() => writeFileSync(join(group, 'cgroup.kill'), '1'))
      ended = frozen && killed && /^populated 0$/m.test(read(join(group, 'cgroup.events')))
    }
    const last = all()
    if (ended && marked(last))
      return last
    if (i === 50) {
      if (!ended)
        (last.change.length > 0 ? last.change : last.unchanged).push({})
      return last
    }
    await sleep(100)
  }
}

const UNREAD = 'unread'

// Whether it is not known of one of them how it ended, or whether that was because of its memory.
const unread = (programs: Program[]): boolean => programs.some((p) => p.killed === undefined || !p.end || (p.end === 'other' && !p.killed))

// The result of a change, a key of `RESULTS`, from what cargo-mutants says and how its test programs ended. `UNREAD`
// when that is not known, because then the memory may have been the reason.
export function judge(summary: string, tested: boolean, programs: Program[]): string {
  if (programs.some((p) => p.killed))
    return 'OutOfMemory'
  // It did not build, or that was stopped.
  if (!tested)
    return ['Unviable', 'Timeout'].includes(summary) ? summary : UNREAD
  if (programs.length === 0 || unread(programs))
    return UNREAD
  // The two must agree.
  if (summary === 'CaughtMutant' && !programs.some((p) => p.end === 'failed'))
    return UNREAD
  if (summary === 'MissedMutant' && !programs.every((p) => p.end === 'passed'))
    return UNREAD
  return summary
}

// What cargo-mutants logs when it fails. Being interrupted is logged as an internal error too.
const TOOL_FAILURE = /^ERROR (?:Worker thread failed: |scenario execution internal error err=(?!interrupted phase=))/m

const UNCHANGED_FAILS = 'the tests fail without any change'

// Runs cargo-mutants until `deadline` and returns whether it finished. Throws unless it did with a good exit code
// or the deadline demonstrably ended it: a failure at the same moment stays a failure.
async function cargoMutants(args: string[], cwd: string, env: typeof process.env, deadline: number): Promise<boolean> {
  // On Unix cargo replaces itself with cargo-mutants, so signals and `MUTANTS` reach cargo-mutants itself.
  const child = spawn('sh', ['-c', 'export MUTANTS=$$; exec cargo mutants "$@"', 'sh', ...args], { cwd, env, stdio: ['ignore', 'inherit', 'pipe'] })
  let stderr = ''
  child.stderr.setEncoding('utf8').on('data', (chunk: string) => {
    stderr += chunk
    process.stderr.write(chunk)
  })

  // The signals that reached it while it still ran.
  const sent = new Set<string>()
  const left = Math.max(0, deadline - Date.now())
  const timers = (['SIGTERM', 'SIGKILL'] as const).map((stop, i) => setTimeout(() => {
    // `kill` returns false when the process is already gone.
    if (child.kill(stop))
      sent.add(stop)
  }, left + i * 20_000))
  // A process it leaves behind may hold the pipe open, which must not outlast the budget.
  child.on('exit', () => timers.push(setTimeout(() => child.stderr.destroy(), 5000)))
  const [code, signal] = await new Promise<[number | null, string | null]>((done, fail) => {
    child.on('error', fail)
    child.on('close', (...ended) => done(ended))
  }).finally(() => timers.forEach((t) => clearTimeout(t)))

  // 0 all noticed, 2 some not noticed, 3 some out of time.
  if (code !== null && [0, 2, 3].includes(code))
    return true
  // CI forces colors.
  const log = stripVTControlCharacters(stderr).trimEnd()
  const failed = TOOL_FAILURE.test(log)
  if (sent.has('SIGKILL') && signal === 'SIGKILL' && !failed)
    return false
  // SIGTERM ends it directly only before its handler is installed. Later it exits with 1, as for most errors, and names the reason last.
  if (sent.has('SIGTERM') && !failed && (signal === 'SIGTERM' || (code === 1 && log.split('\n').at(-1) === 'Error: interrupted')))
    return false
  if (code === 4)
    throw new Error(UNCHANGED_FAILS)
  throw new Error(`cargo-mutants failed with ${signal ? `signal ${signal}` : `exit code ${code}`}${signal === 'SIGKILL' ? ', as it does when a test program cannot get its memory cap' : ''}`)
}

async function run(dir: string, job: number, deadline: number): Promise<JobResult> {
  const { others, changes } = readJson<Plan>(join(dir, 'plan.json'))
  const memoryGroup = process.env['MEMORY_GROUP']
  if (!memoryGroup)
    return { results: {}, stopped: false, broken: 'the memory of the tests cannot be capped, because MEMORY_GROUP was not set up' }
  // cargo-mutants would make a copy and build from the start for every change. It works in this one copy instead,
  // which nothing uses after a stop.
  const crates = join(resolve(dir), 'crates')
  cpSync(join(ROOT, 'crates'), crates, { recursive: true, filter: (path) => path !== join(ROOT, 'crates/target') })
  // Cargo looks for its settings in the directories above, too.
  cpSync(join(ROOT, '.cargo'), join(resolve(dir), '.cargo'), { recursive: true })

  // How long the tests may take, once they ran on the unchanged code.
  const limits = new Map<string, number>()
  const results: JobResult['results'] = {}
  let calls = 0
  // Whether the time was up, and whether that was before the tests had passed without any change.
  let [stopped, unchanged] = [false, false]
  // Runs the tests of the crate, or only those of `users`. Returns nothing when the time was up before the result.
  const check = async ({ name, part, shard }: Change, users: string[]): Promise<string | undefined> => {
    const suite = [part, ...users].join()
    const limit = limits.get(suite)
    const runner = [...RUNNER, users.length > 0 ? `iso4-${part}` : '']
    const out = join(resolve(dir), 'out')
    rmSync(out, { recursive: true, force: true })
    mkdirSync(out)
    const group = join(memoryGroup, String(calls++))
    mkdirSync(group)
    writeFileSync(join(group, 'cgroup.subtree_control'), '+memory')
    // cargo-mutants writes it after the tests ran on the unchanged code, and again at the end.
    const outcomesPath = join(out, 'mutants.out/outcomes.json')
    const finished = await cargoMutants([
      '--in-place',
      ...['--package', `iso4-${part}`],
      ...['--shard', shard],
      ...users.map((user) => `--cargo-arg=--package=${user}`),
      `--cargo-arg=--config=target.'cfg(unix)'.runner=${JSON.stringify(runner)}`,
      // Build scripts run engine code, so a change can hang the build, which cargo-mutants does not limit by itself.
      // The limit does not apply to the unchanged code. A changed build took 16 seconds at most on a standard runner.
      ...['--build-timeout', '120'],
      // The first time, cargo-mutants runs the tests on the unchanged code before it makes the change.
      ...limit === undefined ? ['--timeout-multiplier', '2'] : ['--baseline', 'skip', '--timeout', String(limit)],
      ...['--output', out, '--annotations', 'none'],
    ], crates, { ...process.env, MEMORY_GROUP: group, MEMORY_CAP: String(MEMORY_CAP * 1024 ** 2), UNCHANGED_RAN: limit === undefined ? outcomesPath : out }, deadline).catch((error: Error) => error)
    // However it ended, so that nothing goes on.
    const memory = await readMemory(group).catch(() => ({ unchanged: [], change: [{}] }))
    if (finished === false) {
      stopped = true
      unchanged = limit === undefined && !existsSync(outcomesPath)
    }
    // What is known about the tests counts first, also when the time was up before cargo-mutants could say it.
    if (memory.unchanged.some((p) => p.killed))
      throw new Error(`the tests need more than ${MEMORY_CAP} MB without any change`)
    // Whether it is known that the tests ran without the change, in this call or an earlier one.
    const ran = limit !== undefined || (memory.unchanged.length > 0 && !unread(memory.unchanged))
    const capped = ran && memory.change.some((p) => p.killed)
    // Final, whatever follows.
    if (capped)
      results[name] = 'OutOfMemory'
    if (finished instanceof Error)
      throw finished
    if (!finished) {
      if (memory.unchanged.some((p) => p.end === 'failed'))
        throw new Error(UNCHANGED_FAILS)
      if (capped)
        return 'OutOfMemory'
      // Before the end of the run without any change there may be no program yet.
      return unread([...memory.unchanged, ...memory.change]) || (!ran && !unchanged) ? UNREAD : undefined
    }

    const { outcomes } = readJson<{ outcomes: Outcome[] }>(outcomesPath)
    const testSeconds = (o: Outcome | undefined): number | undefined => o?.phase_results.find((p) => p.phase === 'Test')?.duration
    if (limit === undefined) {
      const baseline = outcomes.find((o) => o.scenario === 'Baseline')
      const seconds = testSeconds(baseline)
      if (baseline?.summary !== 'Success' || seconds === undefined)
        throw new Error('the tests did not pass on the unchanged code')
      // The next change runs the tests on the unchanged code again.
      if (!ran)
        return UNREAD
      // What cargo-mutants itself used for this first change.
      limits.set(suite, Math.max(20, Math.ceil(seconds * 2)))
    }
    const outcome = outcomes.find((o) => o.scenario !== 'Baseline' && o.scenario.Mutant.name === name)
    if (outcome === undefined || !(outcome.summary in RESULTS))
      throw new Error(`cargo-mutants gave no result for ${name}`)
    return judge(outcome.summary, testSeconds(outcome) !== undefined, memory.change)
  }

  // How many changes have tests that ended in a way that is not known.
  let unknown = 0
  const end = (...broken: string[]): JobResult => {
    if (unknown > 0)
      broken.push(`${unknown} changes count as not run, because it could not be read how their tests ended or whether they ran out of memory`)
    return { results, stopped, ...unchanged ? { unchanged } : {}, ...broken.length > 0 ? { broken: broken.join('; ') } : {} }
  }
  try {
    for (const change of changes.filter((c) => c.job === job)) {
      stopped ||= deadline <= Date.now()
      if (stopped)
        break
      const users = others[change.part]!
      let result = await check(change, [])
      // Out of memory is final.
      if ((result === 'MissedMutant' || result === 'Timeout') && users.length > 0) {
        const second = await check(change, users)
        // Out of time in one of the two stays that, unless a test noticed the change. One that breaks the build of a
        // crate that uses this one does not build.
        result = second === 'MissedMutant' ? result : second
      }
      if (result === UNREAD)
        unknown++
      else if (result !== undefined)
        results[change.name] = result
    }
    return end()
  } catch (error) {
    return end((error as Error).message)
  }
}

if (import.meta.main) {
  const [command, dir, ...rest] = process.argv.slice(2)
  const [job, deadline] = rest.map(Number)
  try {
    if (command === 'select' && dir && rest[0]) {
      select(dir, rest[0])
    } else if (command === 'plan' && dir) {
      plan(dir)
    } else if (command === 'run' && dir && job! > 0 && deadline! > 0) {
      const result = await run(dir, job!, deadline! * 1000).catch((error: Error): JobResult => ({ results: {}, stopped: false, broken: error.message }))
      writeFileSync(join(dir, `job-${job}.json`), JSON.stringify(result))
      console.log(`${Object.keys(result.results).length} changes tried${result.stopped ? ', then the time was up' : ''}`)
      if (result.broken !== undefined)
        throw new Error(result.broken)
    } else if (command === 'program') {
      process.exitCode = await runProgram(dir!, rest)
    } else if (command === 'join' && dir) {
      const whole = readJson<Plan>(join(dir, 'plan.json'))
      const { text, broken } = joinJobs(whole, Array.from({ length: whole.jobs }, (_, i) => {
        const path = join(dir, `job-${i + 1}.json`)
        return existsSync(path) ? readJobResult(path) : undefined
      }))
      print(text)
      process.exitCode = broken ? 1 : 0
    } else {
      console.error('usage: mutation-rust.ts select <new directory> <base commit> | plan <directory> | run <directory> <job> <deadline> | join <directory>')
      process.exitCode = 1
    }
  } catch (error) {
    // For a job, `join` says it in the summary.
    ;(command === 'run' || command === 'program' ? console.error : print)(`### ${TITLE}: broken: ${(error as Error).message}`)
    process.exitCode = 1
  }
}
