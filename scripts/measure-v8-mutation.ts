#!/usr/bin/env node
/* eslint-disable no-console */
// Throwaway: measures how long five changes to a Rust part with V8 take. Exits 1
// when the tests are red without a change, when a tool fails, or when the running
// program was not the changed one. Reaching the deadline is a result, not an error.
//
// node scripts/measure-v8-mutation.ts <core|server> <base commit> <new directory> <job start> <deadline>
// (the last two in seconds since 1970)

import { execFileSync, spawn } from 'node:child_process'
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import process from 'node:process'
import { stripVTControlCharacters } from 'node:util'

const WANTED = 5
const FINGERPRINT_TEST = 'crates/server/tests/measurement_fixture.rs'
const ROOT = resolve(import.meta.dirname, '..')
const CRATES = join(ROOT, 'crates')

interface Mutant {
  name: string
  file: string
  span: { start: { line: number }, end: { line: number } }
}
interface Outcome {
  scenario: 'Baseline' | { Mutant: Mutant }
  summary: string
  log_path: string
  phase_results: { phase: 'Build' | 'Test', duration: number }[]
}
interface Fingerprint { exe: string, built: string, runningSha256: string, builtSha256: string, answer: string }

const RESULTS: Record<string, string> = {
  CaughtMutant: 'noticed',
  MissedMutant: 'not noticed',
  Unviable: 'does not build',
  Timeout: 'out of time',
}

const [part, base, directory, jobStart, deadline] = process.argv.slice(2)
if ((part !== 'core' && part !== 'server') || !base || !directory || !(Number(jobStart) > 0) || !(Number(deadline) > 0)) {
  console.error('usage: measure-v8-mutation.ts <core|server> <base commit> <new directory> <job start> <deadline>')
  process.exit(1)
}
const dir = resolve(directory)
mkdirSync(dir)

const seconds = (n: number): string => `${n.toFixed(1)} s`
function print(markdown: string): void {
  console.log(markdown)
  const summary = process.env['GITHUB_STEP_SUMMARY']
  if (summary)
    appendFileSync(summary, `${markdown}\n\n`)
}

// The lines the fixture adds to the product, with paths relative to `crates/` as cargo-mutants wants them.
const diff = execFileSync('git', [
  '-c',
  'core.quotePath=off',
  'diff',
  '--no-ext-diff',
  '--no-color',
  '--src-prefix=a/',
  '--dst-prefix=b/',
  '--unified=0',
  '--inter-hunk-context=0',
  '--no-renames',
  '--relative',
  base,
  '--',
  `${part}/src`,
], { cwd: CRATES }).toString()
const diffPath = join(dir, 'fixture.diff')
writeFileSync(diffPath, diff)

const added = new Set<string>()
let file = ''
for (const line of diff.split('\n')) {
  const hunk = /^@@ -\S+ \+(\d+)(?:,(\d+))? @@/.exec(line)
  if (line.startsWith('+++ b/')) {
    file = line.slice('+++ b/'.length)
  } else if (hunk) {
    for (let n = 0; n < Number(hunk[2] ?? 1); n++)
      added.add(`${file}:${Number(hunk[1]) + n}`)
  }
}

// The first five of the tool's own list that lie completely on added lines.
const args = ['mutants', '--package', `iso4-${part}`, '--in-diff', diffPath]
function list(extra: string[]): Mutant[] {
  const out = execFileSync('cargo', [...args, ...extra, '--list', '--json'], { cwd: CRATES, maxBuffer: 1024 ** 3, stdio: ['ignore', 'pipe', 'inherit'] }).toString()
  return out.trim() === '' ? [] : JSON.parse(out) as Mutant[]
}
const listed = list(['--no-config'])
const inside = listed.filter((m) => {
  for (let n = m.span.start.line; n <= m.span.end.line; n++) {
    if (!added.has(`${m.file}:${n}`))
      return false
  }
  return true
})
const chosen = inside.slice(0, WANTED)
const config = join(dir, 'mutants.toml')
writeFileSync(config, `examine_re = ${JSON.stringify(chosen.map((m) => `^${m.name.replace(/\W/gu, (c) => `\\x{${c.codePointAt(0)!.toString(16)}}`)}$`))}\n`)
const confirmed = list(['--config', config])
if (chosen.length !== WANTED || JSON.stringify(confirmed.map((m) => m.name)) !== JSON.stringify(chosen.map((m) => m.name)))
  throw new Error(`expected exactly ${WANTED} changes on the fixture lines, got ${chosen.length} chosen and ${confirmed.length} confirmed`)

print([
  `### Five changes in \`iso4-${part}\``,
  '',
  `cargo-mutants lists ${listed.length} changes for the added lines, ${inside.length} of them completely inside. The first ${WANTED}:`,
  '',
  '```text',
  ...chosen.map((m) => m.name),
  '```',
].join('\n'))

// cargo-mutants copies `crates/` to a new directory and first runs the tests there without a change.
const started = Date.now()
const child = spawn('cargo', [...args, '--config', config, '--output', dir, '--annotations', 'none'], { cwd: CRATES, stdio: 'inherit' })
let stopped = false
let hardStop: ReturnType<typeof setTimeout> | undefined
const timer = setTimeout(() => {
  stopped = true
  child.kill('SIGTERM')
  hardStop = setTimeout(() => child.kill('SIGKILL'), 60_000)
}, Math.max(0, Number(deadline) * 1000 - started))
const code = await new Promise<number | null>((done, fail) => {
  child.on('error', fail)
  child.on('close', done)
})
clearTimeout(timer)
clearTimeout(hardStop)
const toolSeconds = (Date.now() - started) / 1000

const outcomesPath = join(dir, 'mutants.out', 'outcomes.json')
const outcomes = existsSync(outcomesPath) ? (JSON.parse(readFileSync(outcomesPath, 'utf8')) as { outcomes: Outcome[] }).outcomes : []

const expectFingerprint = part === 'server' && existsSync(join(ROOT, FINGERPRINT_TEST))
const problems: string[] = []
const rows = outcomes.map((outcome) => {
  const name = outcome.scenario === 'Baseline' ? 'no change' : outcome.scenario.Mutant.name
  const log = stripVTControlCharacters(readFileSync(join(dir, 'mutants.out', outcome.log_path), 'utf8'))
  const time = (phase: string): number | null => outcome.phase_results.find((p) => p.phase === phase)?.duration ?? null
  const fingerprints = [...log.matchAll(/^MEASUREMENT-FINGERPRINT (\{.*\})$/gm)].map((m) => JSON.parse(m[1]!) as Fingerprint)
  const result = outcome.scenario === 'Baseline' ? (outcome.summary === 'Success' ? 'tests green' : 'tests red') : RESULTS[outcome.summary]
  if (!result)
    problems.push(`${name}: unknown result ${outcome.summary}`)
  return {
    name,
    result: result ?? outcome.summary,
    buildSeconds: time('Build'),
    testSeconds: time('Test'),
    failedTests: [...log.matchAll(/^---- (.+) stdout ----$/gm)].map((m) => m[1]!),
    fingerprint: fingerprints[0] ?? null,
  }
})

const baseline = rows.find((r) => r.name === 'no change')
const mutants = rows.filter((r) => r.name !== 'no change')
if (expectFingerprint) {
  const seen = new Map<string, string>()
  // Only a scenario whose tests ran to an end can have started the program.
  for (const { name, result, fingerprint } of rows.filter((r) => ['tests green', 'noticed', 'not noticed'].includes(r.result))) {
    if (!fingerprint) {
      problems.push(`${name} (${result}): no fingerprint of the running program`)
      continue
    }
    if (fingerprint.exe !== fingerprint.built || fingerprint.runningSha256 !== fingerprint.builtSha256)
      problems.push(`${name}: the running program is not the one this build made`)
    const other = seen.get(fingerprint.runningSha256)
    if (other)
      problems.push(`${name}: the running program is the same as for: ${other}`)
    seen.set(fingerprint.runningSha256, name)
  }
}

const measured = {
  part,
  incremental: process.env['CARGO_INCREMENTAL'] ?? null,
  stoppedAtDeadline: stopped,
  exitCode: code,
  tested: mutants.filter((r) => r.testSeconds !== null).length,
  finished: mutants.length,
  wanted: WANTED,
  secondsBeforeTool: started / 1000 - Number(jobStart),
  toolSeconds,
  // Copying the tree and whatever a stopped run did not finish.
  toolSecondsOutsideScenarios: toolSeconds - rows.reduce((sum, r) => sum + (r.buildSeconds ?? 0) + (r.testSeconds ?? 0), 0),
  jobSecondsSoFar: Date.now() / 1000 - Number(jobStart),
  scenarios: rows,
}
writeFileSync(join(dir, 'measured.json'), JSON.stringify(measured, null, 2))

const out: string[] = []
if (stopped)
  out.push(`**Stopped at the deadline.** ${baseline ? `${mutants.length} of ${WANTED} changes have a result.` : 'Nothing was measured: the tests on the unchanged code had not finished.'}`, '')
out.push(`Built and tested: **${measured.tested} of ${WANTED}** changes.`, '')
out.push('| change | result | build | tests | together | failed tests |', '| --- | --- | ---: | ---: | ---: | --- |')
for (const r of rows) {
  const cell = (n: number | null): string => n === null ? '–' : seconds(n)
  out.push(`| ${r.name.replaceAll('|', '\\|')} | ${r.result} | ${cell(r.buildSeconds)} | ${cell(r.testSeconds)} | ${seconds((r.buildSeconds ?? 0) + (r.testSeconds ?? 0))} | ${r.failedTests.join(', ') || '–'} |`)
}
for (const { name } of chosen) {
  if (!mutants.some((r) => r.name === name))
    out.push(`| ${name.replaceAll('|', '\\|')} | not run | – | – | – | – |`)
}
out.push(
  '',
  '| time | |',
  '| --- | ---: |',
  `| job steps before cargo-mutants | ${seconds(measured.secondsBeforeTool)} |`,
  `| cargo-mutants, all of it | ${seconds(toolSeconds)} |`,
  `| of that, copying and unfinished work | ${seconds(measured.toolSecondsOutsideScenarios)} |`,
  `| job until this report | ${seconds(measured.jobSecondsSoFar)} |`,
)
if (part === 'server') {
  out.push('', expectFingerprint
    ? 'SHA-256 of `/proc/<pid>/exe` of the running program (its answer without a change: `3 4 4`):'
    : 'The test that starts the program is not in this checkout, so there are no fingerprints.')
  if (expectFingerprint)
    out.push('', '```text', ...rows.flatMap((r) => r.fingerprint ? [`${r.fingerprint.runningSha256}  ${r.fingerprint.exe}  answer ${r.fingerprint.answer}  ${r.name}`] : []), '```')
}
if (problems.length > 0)
  out.push('', '**This measurement does not hold:**', '', ...problems.map((p) => `- ${p}`))
print(out.join('\n'))
console.log(`MEASURED ${JSON.stringify(measured)}`)

// Exit codes: 0 all noticed, 2 some not noticed, 3 some out of time, 4 tests red before any change.
if (code === 4 || (baseline && baseline.result !== 'tests green')) {
  print('The tests fail without any change, so nothing was measured.')
  process.exit(1)
}
if (!stopped && code !== 0 && code !== 2 && code !== 3) {
  print(`cargo-mutants failed with exit code ${code}.`)
  process.exit(1)
}
if (!stopped && (!baseline || mutants.length !== WANTED)) {
  print(`cargo-mutants ended by itself with ${mutants.length} of ${WANTED} results.`)
  process.exit(1)
}
if (problems.length > 0)
  process.exit(1)
