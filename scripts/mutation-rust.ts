#!/usr/bin/env node
/* eslint-disable no-console */
// Changes the Rust lines a PR adds or changes, one at a time, and lists the
// changes no test notices. Report only: exits 1 only when something is broken,
// not when the time is up (.github/workflows/mutation.yml runs it, one job per group of parts).
//
// node scripts/mutation-rust.ts select <base commit> <new directory> <light|v8>
// node scripts/mutation-rust.ts run <same directory> <minutes since select>

import { execFileSync, spawn } from 'node:child_process'
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import process from 'node:process'
import { stripVTControlCharacters } from 'node:util'

interface Group { title: string, parts: string[], args: string[] }
export const GROUPS: Record<'light' | 'v8', Group> = {
  light: { title: 'Rust', parts: ['wire', 'pool'], args: [] },
  // Core's build script runs engine code, so a change can hang the build, which cargo-mutants does not limit by itself.
  // The limit does not apply to the unchanged code. A changed build took 12 seconds at most on a standard runner.
  v8: { title: 'Rust with V8', parts: ['core', 'server'], args: ['--build-timeout', '120'] },
}
// Declared as modules that only tests and benches compile, which the files themselves do not show.
const TEST_FILES = ['crates/core/src/testing.rs', 'crates/core/src/testval.rs', 'crates/core/src/v8/testsupport.rs']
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
      file?.lines.push(...added.map((_, n) => start + n))
      hunks.push({ file, start, removed, added })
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
    if (line && isTelling(line.text))
      places.set(line.text, [...places.get(line.text) ?? [], r])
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
    if (hunk !== origin && hunk.removed.length > 0 && origin.added.length > 0)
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
const OPAQUE = /\/\/.*|\/\*|\b[bc]?r(#*)"[\s\S]*?"\1|"(?:\\[\s\S]|[^"\\])*"|'(?:\\.[^']*|[^\\'\n])'/gu
const ATTRIBUTES = /(?:#\[(?:[^[\]]|\[[^[\]]*\])*\]\s*)+/g
const TEST_ATTRIBUTE = /#\[\s*(?:(?:\w+::)*test\s*[\](]|cfg\(\s*test\s*,?\s*\))/
// Items and `let` can have a comma outside brackets, as in `<A, B>`. Behind anything else, such as a field, a comma ends it.
const KEEPS_COMMAS = /^(?:pub\b(?:\([^)]*\))?\s*)?(?:(?:async|const|enum|extern|fn|impl|let|mod|static|struct|trait|type|union|unsafe|use)\b|[\w:]+!)/
// After a `}`, these show that the same statement goes on.
const GOES_ON = /\s*(?:(?:as|else|in)\b|&&|[=|.?;,])/y

// Blanks what `OPAQUE` finds, because brackets inside do not count. Rust's block comments nest.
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
    out += code.slice(match.index, end).replace(/[^\n]+/g, ' ')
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
  // The feature `test-support` is only on for tests and benches.
  const code = blankOpaque(source.join('\n').replace(/\bfeature\s*=\s*"test-support"/g, (text) => `test${text.replace(/[^\n]/g, '')}`))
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
    for (let n = lineAt(index); n <= lineAt(end); n++)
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

export function selectLines(files: Map<string, AddedLines>, parts: string[], read: (path: string) => string): Selection {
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
    if (top !== 'crates' || !parts.includes(part!)) {
      skip(lines.length, 'in a part this job does not check')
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
    const skips = { tests: 0, comments: 0, moved: 0 }
    const hunks: { start: number, text: string[] }[] = []
    for (const n of lines) {
      const text = source[n - 1]!
      if (tests.has(n)) {
        skips.tests++
        continue
      }
      if (/^\s*(?:\/\/|$)/.test(text)) {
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
      out.push(`@@ -${start - 1 - inserted},0 +${start},${text.length} @@`, ...text.map((l) => `+${l}`))
      inserted += text.length
    }
  }
  return { diff: out.length > 0 ? `${out.join('\n')}\n` : '', count, skipped }
}

// The parts of cargo-mutants' JSON this script reads.
export interface Mutant {
  name: string
  file: string
  span: { start: { line: number }, end: { line: number } }
}
export interface Outcome { scenario: 'Baseline' | { Mutant: Pick<Mutant, 'name'> }, summary: string }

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

const NOTICED = 'noticed by a test'
const NOT_NOTICED = 'not noticed'
const NOT_RUN = 'not run'
const UNVIABLE = 'does not build'
const TIMEOUT = 'out of time'
const RESULTS: Record<string, string> = {
  CaughtMutant: NOTICED,
  MissedMutant: NOT_NOTICED,
  Unviable: UNVIABLE,
  Timeout: TIMEOUT,
}

export interface Report {
  text: string
  // Why no change has a result. Missing when at least one has.
  unmeasured?: string | undefined
}

const notRunList = (names: string[]): string => ['**not run**', '', '```text', ...names, '```'].join('\n')

// `mutants` is the full list made before the run. Whatever has no result is
// "not run", which only a run stopped early may leave behind.
export function report(mutants: Mutant[], outcomes: Outcome[], stopped: boolean): Report {
  const baseline = outcomes.find((o) => o.scenario === 'Baseline')
  // cargo-mutants records no baseline when it is stopped during it, so a recorded one that is not green really failed.
  if (baseline ? baseline.summary !== 'Success' : !stopped)
    throw new Error('the tests did not pass on the unchanged code')
  // It writes the baseline first, so being stopped does not explain this.
  if (!baseline && outcomes.length > 0)
    throw new Error('there are results for changes but none for the unchanged code')
  const summaries = new Map(outcomes.flatMap((o) => o.scenario === 'Baseline' ? [] : [[o.scenario.Mutant.name, o.summary]]))
  const known = new Set(mutants.map((m) => m.name))
  if (known.size !== mutants.length || [...summaries.keys()].some((name) => !known.has(name)))
    throw new Error('the results do not match the list of changes made before the run')
  const groups = new Map<string, string[]>([NOTICED, NOT_NOTICED, NOT_RUN, UNVIABLE, TIMEOUT].map((r) => [r, []]))
  for (const { name } of mutants)
    groups.get(RESULTS[summaries.get(name) ?? ''] ?? NOT_RUN)!.push(`crates/${name}`)

  const notRun = groups.get(NOT_RUN)!.length
  if (notRun > 0 && !stopped)
    throw new Error(`the run ended by itself but ${notRun} changes have no result`)
  if (notRun === mutants.length) {
    return {
      text: notRunList(groups.get(NOT_RUN)!),
      unmeasured: `the time was up before ${baseline ? 'any change had a result' : 'the tests finished on the unchanged code'}`,
    }
  }

  const lines = ['| result | changes |', '| --- | ---: |']
  for (const [result, names] of groups)
    lines.push(`| ${result} | ${names.length} |`)
  for (const result of [NOT_NOTICED, NOT_RUN, TIMEOUT]) {
    const names = groups.get(result)!
    if (names.length > 0)
      lines.push('', `**${result}**`, '', '```text', ...names, '```')
  }
  lines.push('', '"Not noticed" means the tests ran and passed with the change, though this tool cannot tell whether any of them reaches the line, while "not run" means the change was never tried to the end.')
  return { text: `${stopped ? 'Stopped when its time was up.\n\n' : ''}${lines.join('\n')}` }
}

// cargo-mutants 27.1.0 adds the name of a change to one of these only after it wrote outcomes.json with its result.
const LISTS = { 'caught.txt': 'CaughtMutant', 'missed.txt': 'MissedMutant', 'unviable.txt': 'Unviable', 'timeout.txt': 'Timeout' }

// The results in the directory `out` of cargo-mutants. It empties and rewrites outcomes.json for every result,
// so a kill can cut that file off, and only then `LISTS` replace it.
export function readOutcomes(out: string, killed: boolean): { outcomes: Outcome[], cut: boolean } {
  if (!existsSync(join(out, 'outcomes.json')))
    return { outcomes: [], cut: false }
  const json = readFileSync(join(out, 'outcomes.json'), 'utf8')
  try {
    return { outcomes: (JSON.parse(json) as { outcomes: Outcome[] }).outcomes, cut: false }
  } catch (error) {
    const head = '{\n  "outcomes": ['
    if (!killed || !head.startsWith(json.slice(0, head.length)))
      throw error
  }
  // outcomes.json is first written after the tests ran on the unchanged code, so the last result in their log is final.
  const baseline = [...readFileSync(join(out, 'log', 'baseline.log'), 'utf8').matchAll(/^\*\*\* result: (.+)$/gm)].at(-1)?.[1]
  const outcomes: Outcome[] = [{ scenario: 'Baseline', summary: baseline === 'Success' ? 'Success' : 'Failure' }]
  for (const [list, summary] of Object.entries(LISTS)) {
    // Without its line break the last name may be cut off too.
    for (const name of readFileSync(join(out, list), 'utf8').split('\n').slice(0, -1))
      outcomes.push({ scenario: { Mutant: { name } }, summary })
  }
  return { outcomes, cut: true }
}

const heading = (title: string, unmeasured?: string): string => unmeasured ? `### ${title}: nothing was measured, because ${unmeasured}` : `### ${title} changes no test notices`

// To the log and, in CI, to the job summary.
export function print(markdown: string): void {
  console.log(markdown)
  const summary = process.env['GITHUB_STEP_SUMMARY']
  if (summary)
    appendFileSync(summary, `${markdown}\n\n`)
}

function select(base: string, dir: string, group: keyof typeof GROUPS): void {
  const { title, parts } = GROUPS[group]
  mkdirSync(dir)
  const git = execFileSync('git', [...DIFF_ARGS, base, '--', '*.rs', ...parts.map((p) => `crates/${p}/src`)], { cwd: ROOT, maxBuffer: 1024 ** 3 })
  const { diff, count, skipped } = selectLines(parseDiff(git.toString()), parts, (p) => readFileSync(join(ROOT, p), 'utf8'))
  writeFileSync(join(dir, 'product.diff'), diff)
  const started = Date.now()

  const missing = parts.filter((p) => !existsSync(join(ROOT, 'crates', p, 'Cargo.toml')))
  const lines = [
    `Report only. Checks the lines this PR adds or changes in ${parts.map((p) => `\`crates/${p}\``).join(' and ')}.`,
    '',
    count > 0 ? `Product lines to check: ${count}.` : 'No product lines to check in this PR.',
  ]
  if (missing.length > 0)
    lines.push('', `Not in this checkout: ${missing.map((p) => `\`crates/${p}\``).join(', ')}.`)
  if (skipped.length > 0)
    lines.push('', 'Skipped:', '', '```text', ...skipped, '```', '', 'Only clear moves are skipped as moved. Where a line may have been moved or edited, it is checked.')
  const text = lines.join('\n')
  writeFileSync(join(dir, 'selection.json'), JSON.stringify({ started, group, text }))
  // The first line of the summary depends on the run, so with product lines `run` prints it all.
  if (count > 0)
    console.log(text)
  else
    print(`${heading(title, 'this PR has no product lines to check')}\n\n${text}`)

  const output = process.env['GITHUB_OUTPUT']
  if (output)
    appendFileSync(output, `product_lines=${count}\n`)
}

// What cargo-mutants logs when it fails. Being interrupted is logged as an internal error too.
const TOOL_FAILURE = /^ERROR (?:Worker thread failed: |scenario execution internal error err=(?!interrupted phase=))/m

// How cargo-mutants ended: by itself, stopped at the deadline, or killed because it did not stop.
type Ending = 'finished' | 'stopped' | 'killed'

// Runs cargo-mutants until `deadline`. Throws unless it finished with one of the `good` exit codes
// or the deadline demonstrably ended it: a failure at the same moment stays a failure.
async function cargoMutants(args: string[], deadline: number, good: number[]): Promise<{ stdout: string, ending: Ending }> {
  // On Unix cargo replaces itself with cargo-mutants, so signals reach cargo-mutants itself.
  const child = spawn('cargo', ['mutants', ...args], { cwd: join(ROOT, 'crates'), stdio: ['ignore', 'pipe', 'pipe'] })
  let [stdout, stderr] = ['', '']
  child.stdout.setEncoding('utf8').on('data', (chunk: string) => {
    stdout += chunk
    if (!args.includes('--list'))
      process.stdout.write(chunk)
  })
  child.stderr.setEncoding('utf8').on('data', (chunk: string) => {
    stderr += chunk
    process.stderr.write(chunk)
  })

  // `kill` returns false when the process is already gone.
  let [asked, forced] = [false, false]
  const timers = [setTimeout(() => {
    asked = child.kill('SIGTERM')
    timers.push(setTimeout(() => {
      forced = child.kill('SIGKILL')
    }, 20_000))
  }, deadline - Date.now())]
  // A process it leaves behind may hold the pipes open, which must not outlast the budget.
  child.on('exit', () => timers.push(setTimeout(() => {
    child.stdout.destroy()
    child.stderr.destroy()
  }, 5000)))
  const [code, signal] = await new Promise<[number | null, string | null]>((done, fail) => {
    child.on('error', fail)
    child.on('close', (...ended) => done(ended))
  }).finally(() => timers.forEach((t) => clearTimeout(t)))

  if (code !== null && good.includes(code))
    return { stdout, ending: 'finished' }
  // CI forces colors.
  const log = stripVTControlCharacters(stderr).trimEnd()
  const failed = TOOL_FAILURE.test(log)
  if (forced && signal === 'SIGKILL' && !failed)
    return { stdout, ending: 'killed' }
  // SIGTERM ends it directly only before its handler is installed. Later it exits with 1, as for most errors, and names the reason last.
  if (asked && !failed && (signal === 'SIGTERM' || (code === 1 && log.split('\n').at(-1) === 'Error: interrupted')))
    return { stdout, ending: 'stopped' }
  if (code === 4)
    throw new Error('the tests fail without any change')
  throw new Error(`cargo-mutants failed with ${signal ? `signal ${signal}` : `exit code ${code}`}`)
}

async function run(dir: string, group: Group, deadline: number): Promise<Report> {
  const diffPath = resolve(dir, 'product.diff')
  const diff = readFileSync(diffPath, 'utf8')
  const parts = group.parts.filter((p) => diff.includes(`\n+++ b/${p}/`))
  const noTimeToStart = 'the time was up before the run could start'
  const partsNotRun = notRunList(parts.map((p) => `crates/${p}`))
  if (deadline <= Date.now())
    return { text: partsNotRun, unmeasured: noTimeToStart }

  const args = [...parts.flatMap((p) => ['--package', `iso4-${p}`]), '--in-diff', diffPath]
  const { stdout: list, ending: listing } = await cargoMutants([...args, '--list', '--json'], deadline, [0])
  if (listing !== 'finished')
    return { text: partsNotRun, unmeasured: 'the time was up before the possible changes were listed' }
  // Prints nothing when the lines hold nothing to change.
  const { inside, reaching } = splitByDiff(list.trim() === '' ? [] : JSON.parse(list) as Mutant[], diff)
  const notMade = reaching.length > 0 ? ['Not made, because they reach into lines this PR does not change:', '', '```text', ...reaching.map((m) => `crates/${m.name}`), '```', '', ''].join('\n') : ''
  if (inside.length === 0)
    return { text: notMade, unmeasured: 'there is nothing to change inside these lines' }
  if (deadline <= Date.now())
    return { text: notMade + notRunList(inside.map((m) => `crates/${m.name}`)), unmeasured: noTimeToStart }

  const config = join(resolve(dir), 'mutants.toml')
  writeFileSync(config, `exclude_re = ${JSON.stringify(reaching.map((m) => `^${RegExp.escape(m.name)}$`))}\n`)
  // cargo-mutants first runs the tests on the unchanged code (its default).
  // Exit codes: 0 all noticed, 2 some not noticed, 3 some out of time, 4 tests red before any change.
  const { ending } = await cargoMutants([...args, ...group.args, '--config', config, '--output', resolve(dir), '--annotations', 'none'], deadline, [0, 2, 3])

  const { outcomes, cut } = readOutcomes(join(dir, 'mutants.out'), ending === 'killed')
  const { text, unmeasured } = report(inside, outcomes, ending !== 'finished')
  if (!cut)
    return { text: notMade + text, unmeasured }
  return {
    text: `${notMade}cargo-mutants was killed while it wrote a result. A result that was lost this way counts as not run.\n\n${text}`,
    unmeasured: unmeasured && 'the time was up before any result was written completely',
  }
}

if (import.meta.main) {
  const [command, first, second, third] = process.argv.slice(2)
  if (command === 'select' && first && second && (third === 'light' || third === 'v8')) {
    select(first, second, third)
  } else if (command === 'run' && first && Number(second) > 0) {
    const { started, group, text: selection } = JSON.parse(readFileSync(join(first, 'selection.json'), 'utf8')) as { started: number, group: keyof typeof GROUPS, text: string }
    const { title } = GROUPS[group]
    try {
      const { text, unmeasured } = await run(first, GROUPS[group], started + Number(second) * 60_000)
      print([heading(title, unmeasured), selection, text].join('\n\n').trimEnd())
    } catch (error) {
      print(`### ${title}: broken, nothing was measured: ${(error as Error).message}\n\n${selection}`)
      process.exitCode = 1
    }
  } else {
    console.error('usage: mutation-rust.ts select <base commit> <new directory> <light|v8> | run <same directory> <minutes since select>')
    process.exit(1)
  }
}
