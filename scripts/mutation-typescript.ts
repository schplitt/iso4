#!/usr/bin/env node
// Changes the TypeScript lines a PR adds or changes, one at a time, and lists the
// changes no test notices. Report only: exits 1 only when something is broken,
// not when the time is up (.github/workflows/mutation.yml runs it).
//
// node scripts/mutation-typescript.ts select <base commit> <new directory>
// node scripts/mutation-typescript.ts run <same directory> <minutes since select>
//
// `run` rewrites the source files in place and puts them back at the end, so it
// needs a checkout nobody else uses. For iso4-sandbox it first builds the native
// program, as `pnpm build:native:dev` does. Its tools have an install of their own:
// pnpm install && pnpm --dir scripts/mutation-tools install --frozen-lockfile
// `select` needs only the first of the two, and none when no product file changed.

import type { SpawnOptions } from 'node:child_process'
import { execFileSync, spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { appendFileSync, existsSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { createRequire, stripTypeScriptTypes } from 'node:module'
import { join, relative, resolve } from 'node:path'
import process from 'node:process'
import type TS from 'typescript'
import type { AddedLines } from './mutation-rust.ts'
import { DIFF_ARGS, parseDiff, print } from './mutation-rust.ts'

// Only the tests of `iso4-sandbox` start the native program.
const PARTS = ['iso4-fetch', 'iso4-sandbox']
const ROOT = resolve(import.meta.dirname, '..')
const TOOLS = join(import.meta.dirname, 'mutation-tools/node_modules/@stryker-mutator')

// Only on use, because a PR without product files selects before anything is installed.
const compiler = (): typeof TS => createRequire(import.meta.url)('typescript') as typeof TS

type Kind = 'product' | 'tests' | 'types' | 'comments'

// The lines with a token, split into the product and the blocks Vitest runs as tests inside a source file.
// Lines end only at \n, as in the diff. The compiler also ends them at characters a string may hold.
function tokenLines(code: string): { product: Set<number>, tests: Set<number> } {
  const ts = compiler()
  const file = ts.createSourceFile('source.ts', code, ts.ScriptTarget.Latest, true)
  const product = new Set<number>()
  const tests = new Set<number>()
  let offset = 0
  let line = 1
  // The walk only goes forward.
  const lineAt = (position: number): number => {
    for (; offset < position; offset++) {
      if (code[offset] === '\n')
        line++
    }
    return line
  }
  const visit = (node: TS.Node, inTest: boolean): void => {
    const children = node.getChildren(file).filter((c) => !ts.isJSDoc(c))
    const start = node.getStart(file)
    if (children.length === 0) {
      // Node leaves a semicolon where it removes a type, and there is nothing to change in one.
      if (start < node.end && node.kind !== ts.SyntaxKind.SemicolonToken) {
        for (let n = lineAt(start); n <= lineAt(node.end - 1); n++)
          (inTest ? tests : product).add(n)
      }
      return
    }
    const block = ts.isIfStatement(node) && node.expression.getText(file) === 'import.meta.vitest' ? node.thenStatement : undefined
    const first = block && lineAt(start)
    for (const child of children) {
      // What follows the block is `else`, which runs in the product.
      visit(child, inTest || (block !== undefined && child.end <= block.end))
      if (child === block) {
        for (let n = first!; n <= lineAt(block.end - 1); n++)
          tests.add(n)
      }
    }
  }
  visit(file, false)
  return { product, tests }
}

// What each line of a source file is, the first line first. Any product code makes it a product line.
export function lineKinds(code: string): Kind[] {
  // Types become spaces, so every line keeps its number.
  const { product, tests } = tokenLines(stripTypeScriptTypes(code))
  const all = tokenLines(code).product
  return code.split('\n').map((_, i) => product.has(i + 1) ? 'product' : tests.has(i + 1) ? 'tests' : all.has(i + 1) ? 'types' : 'comments')
}

export interface Selection {
  // Per part the lines a change may touch, as Stryker's `mutate` patterns: product lines and the comments and types between them.
  ranges: Record<string, string[]>
  // Number of product lines in `ranges`, without comments, blank lines and types.
  count: number
  // One entry per file and reason.
  skipped: string[]
}

export function selectLines(files: Map<string, AddedLines>, read: (path: string) => string): Selection {
  const ranges: Record<string, string[]> = {}
  const skipped: string[] = []
  let count = 0
  for (const [path, { lines, moved }] of files) {
    if (lines.length === 0)
      continue
    const skip = (n: number, reason: string): void => {
      if (n > 0)
        skipped.push(`${path}: ${n} ${n === 1 ? 'line' : 'lines'}, ${reason}`)
    }
    const [top, part, dir, ...rest] = path.split('/')
    if (top !== 'packages' || !PARTS.includes(part!)) {
      skip(lines.length, 'in a part this job does not check')
      continue
    }
    if (dir !== 'src' || /(?:^|\/)(?:tests?|__tests__)\/|\.(?:test|spec)\.ts$/.test(rest.join('/'))) {
      skip(lines.length, 'tests or other code outside the product')
      continue
    }
    // Stryker reads the name as a pattern.
    if (!/^[\w./-]+$/.test(path))
      throw new Error(`cannot check a file with this name: ${path}`)
    const code = read(path)
    if (code.split('\n', 5).some((l) => l.includes('@generated'))) {
      skip(lines.length, 'generated')
      continue
    }

    const kinds = lineKinds(code)
    const skips = { tests: 0, comments: 0, types: 0, moved: 0 }
    const spans: { start: number, end: number }[] = []
    for (const n of lines) {
      const kind = kinds[n - 1]!
      const skipped = kind !== 'product' ? kind : moved.has(n) ? 'moved' : undefined
      if (skipped)
        skips[skipped]++
      if (skipped === 'tests' || skipped === 'moved')
        continue
      const last = spans.at(-1)
      if (last?.end === n - 1)
        last.end = n
      else
        spans.push({ start: n, end: n })
    }
    skip(skips.tests, 'tests')
    skip(skips.comments, 'comments or blank')
    skip(skips.types, 'types')
    skip(skips.moved, 'moved')
    const product = lines.length - skips.tests - skips.comments - skips.types - skips.moved
    if (product === 0)
      continue
    count += product
    ranges[part!] = [...ranges[part!] ?? [], ...spans.map(({ start, end }) => `${[dir, ...rest].join('/')}:${start}-${end}`)]
  }
  return { ranges, count, skipped }
}

// The parts of Stryker's objects this script reads. Lines and columns start at 0.
export interface Mutant {
  id: string
  fileName: string
  mutatorName: string
  replacement: string
  location: { start: Position, end: Position }
}
interface Position { line: number, column: number }

// `ERR_ABORTED`, `ENOENT`, `E2BIG`
const CODE_TEXT = /\b(?:E[A-Z\d]{2,}|[A-Z][A-Z\d]*_[A-Z\d_]+)\b/
const CODE_CHARACTER = /[A-Z\d_]/

const span = ({ start, end }: Mutant['location']): string => `${start.line}:${start.column}-${end.line}:${end.column}`

// Where a source file holds text that only people can read: fixed strings in a statement `process.stderr.write(...)`.
// Error messages are not among them, because code that catches the error can read them. Neither is a template
// with values in it: emptying it also drops their conversion to text, which can run code or throw.
export function messageTexts(code: string): Set<string> {
  const ts = compiler()
  const file = ts.createSourceFile('source.ts', code, ts.ScriptTarget.Latest, true)
  const found = new Set<string>()

  // Any use of `process` that could replace its stderr rules out the whole file. So only Node's own may be there,
  // imported once and by default, and its stderr may only be written to. A change from another file stays unseen.
  let imports = 0
  let safe = true
  const checkUses = (node: TS.Node): void => {
    const { parent } = node
    if (ts.isStringLiteralLike(node) && /^(?:node:)?process$/.test(node.text)) {
      imports++
      const clause = ts.isImportDeclaration(parent) ? parent.importClause : undefined
      safe &&= node.text === 'node:process' && clause?.name?.text === 'process' && !clause.namedBindings
    } else if (ts.isIdentifier(node) && node.text === 'process' && !ts.isImportClause(parent)) {
      const member = ts.isPropertyAccessExpression(parent) && parent.expression === node ? parent : undefined
      const call = member?.parent.parent
      safe &&= member !== undefined && (member.name.text !== 'stderr'
        || (ts.isCallExpression(call!) && call.expression === member.parent && call.expression.getText(file) === 'process.stderr.write'))
    }
    ts.forEachChild(node, checkUses)
  }
  checkUses(file)
  if (!safe || imports !== 1)
    return found

  // Lines and columns as Stryker counts them.
  const position = (offset: number): Position => {
    const { line, character } = file.getLineAndCharacterOfPosition(offset)
    return { line, column: character }
  }
  // Whether the text may have a character of a code at its `side`. `beyond` says so for what an empty text would leave there.
  const touchesCode = (node: TS.Expression, side: 'start' | 'end', beyond: boolean): boolean => {
    if (ts.isParenthesizedExpression(node))
      return touchesCode(node.expression, side, beyond)
    if (ts.isConditionalExpression(node))
      return touchesCode(node.whenTrue, side, beyond) || touchesCode(node.whenFalse, side, beyond)
    if (ts.isBinaryExpression(node) && node.operatorToken.kind === ts.SyntaxKind.PlusToken) {
      const [outer, inner] = side === 'start' ? [node.left, node.right] : [node.right, node.left]
      return touchesCode(outer, side, touchesCode(inner, side, beyond))
    }
    const text = ts.isStringLiteralLike(node)
      ? node.text
      : ts.isTemplateExpression(node) ? (side === 'start' ? node.head : node.templateSpans.at(-1)!.literal).text : undefined
    if (ts.isStringLiteralLike(node) && text === '')
      return beyond
    // Without a text here the value is unknown.
    return !text || CODE_CHARACTER.test(side === 'start' ? text[0]! : text.at(-1)!)
  }
  // `before` and `after` say whether a character of a code may stand next to the text, so that both may be parts of one code.
  const collectTexts = (node: TS.Expression, before: boolean, after: boolean): void => {
    if (ts.isParenthesizedExpression(node)) {
      collectTexts(node.expression, before, after)
    } else if (ts.isConditionalExpression(node)) {
      collectTexts(node.whenTrue, before, after)
      collectTexts(node.whenFalse, before, after)
    } else if (ts.isBinaryExpression(node) && node.operatorToken.kind === ts.SyntaxKind.PlusToken) {
      collectTexts(node.left, before, touchesCode(node.right, 'start', after))
      collectTexts(node.right, touchesCode(node.left, 'end', before), after)
    } else if (ts.isStringLiteralLike(node) && !CODE_TEXT.test(node.text)
      && !(before && touchesCode(node, 'start', after)) && !(after && touchesCode(node, 'end', before))) {
      found.add(span({ start: position(node.getStart(file)), end: position(node.end) }))
    }
  }
  const visit = (node: TS.Node): void => {
    if (ts.isExpressionStatement(node) && ts.isCallExpression(node.expression)) {
      const { expression: callee, arguments: args } = node.expression
      if (callee.getText(file) === 'process.stderr.write' && args.length === 1)
        collectTexts(args[0]!, false, false)
    }
    ts.forEachChild(node, visit)
  }
  visit(file)
  return found
}

// Tells the changes that only touch message text from all others. `sources` are the files before Stryker rewrote them.
function messagesIn(cwd: string, sources: Map<string, string>): (mutant: Mutant) => boolean {
  const texts = new Map([...sources].map(([name, code]) => [name, messageTexts(code)]))
  return ({ fileName, mutatorName, location }) => mutatorName === 'StringLiteral' && texts.get(relative(cwd, fileName))!.has(span(location))
}

// What one run of Stryker left behind, in this order. A run that was stopped lacks the end.
export type Event = { tests: number } | { mutants: Mutant[] } | { id: string, status: string, reason?: string | undefined }

// Stryker loads this file as a plugin. Its own reports only appear at the end of
// a run, so one that was stopped would leave nothing.
export const strykerPlugins = [{
  kind: 'Reporter',
  name: 'events',
  factory: () => {
    const write = (event: Event): void => appendFileSync(process.env['MUTATION_EVENTS']!, `${JSON.stringify(event)}\n`)
    return {
      // Comes only after the tests passed on the unchanged code.
      // Skipped tests are in the list too, only status 0 is a passed one.
      onDryRunCompleted: ({ result }: { result: { tests: { status: number }[] } }) => write({ tests: result.tests.filter((t) => t.status === 0).length }),
      onMutationTestingPlanReady: ({ mutantPlans }: { mutantPlans: { mutant: Mutant }[] }) =>
        write({ mutants: mutantPlans.map(({ mutant: { id, fileName, mutatorName, replacement, location } }) => ({ id, fileName, mutatorName, replacement, location })) }),
      onMutantTested: ({ id, status, statusReason: reason }: { id: string, status: string, statusReason?: string }) => write({ id, status, reason }),
    }
  },
}]

const NOTICED = 'noticed by a test'
const NOT_NOTICED = 'not noticed'
const NOT_TESTED = 'not tested at all'
const NOT_RUN = 'not run'
const UNVIABLE = 'does not build'
const TIMEOUT = 'out of time'
const RESULTS: Record<string, string> = {
  Killed: NOTICED,
  Survived: NOT_NOTICED,
  NoCoverage: NOT_TESTED,
  CompileError: UNVIABLE,
  Timeout: TIMEOUT,
}
// Stryker takes a test or hook that hit Vitest's own time limit for a failed test, or for an error outside a test.
// The limit is any number JavaScript prints, such as 0.5 or 1e-7.
const DEADLINE = /(?:Test|Hook) timed out in \d[\d.e+-]*ms\.\nIf this is a long-running (?:test|hook), pass a timeout value|The (?:setup|teardown) phase of "\w+" hook timed out after \d[\d.e+-]*ms\./
// Stryker's other results say nothing about the tests.
const NOT_RUN_BECAUSE: Record<string, string> = {
  RuntimeError: ' (broke the test run outside a test)',
  Ignored: ' (switched off by a comment in the code)',
}

export interface Report {
  text: string
  // Why no change has a result. Missing when at least one has.
  unmeasured?: string | undefined
  // Whether the time was up before every change had a result.
  incomplete: boolean
}

// `describe` names a change. Whatever has no result is "not run", which only a
// run stopped early may leave behind. Changes that `isMessage` picks are counted and listed apart.
export function report(events: Event[], stopped: boolean, describe: (mutant: Mutant) => string, isMessage: (mutant: Mutant) => boolean = () => false): Report {
  const tests = events.find((e) => 'tests' in e)?.tests
  if (tests === undefined && stopped)
    return { text: '', unmeasured: 'the time was up before the tests finished on the unchanged code', incomplete: true }
  if (!tests)
    throw new Error('no test passed on the unchanged code')
  const mutants = events.find((e) => 'mutants' in e)?.mutants
  if (!mutants && stopped)
    return { text: '', unmeasured: 'the time was up before the changes were listed', incomplete: true }
  if (!mutants)
    throw new Error('there is no list of changes')
  const results = new Map(events.flatMap((e) => 'status' in e ? [[e.id, e]] : []))
  const known = new Set(mutants.map((m) => m.id))
  if (known.size !== mutants.length || [...results.keys()].some((id) => !known.has(id)))
    throw new Error('the results do not match the list of changes made before the run')
  const missing = mutants.length - results.size
  if (missing > 0 && !stopped)
    throw new Error(`the run ended by itself but ${missing} changes have no result`)
  if (mutants.length === 0)
    return { text: '', unmeasured: 'there is nothing to change inside these lines', incomplete: false }

  const emptyGroups = (): Map<string, string[]> => new Map([NOTICED, NOT_NOTICED, NOT_TESTED, NOT_RUN, UNVIABLE, TIMEOUT].map((r) => [r, []]))
  const [groups, messages] = [emptyGroups(), emptyGroups()]
  for (const mutant of mutants) {
    const { status, reason = '' } = results.get(mutant.id) ?? { status: '' }
    const into = isMessage(mutant) ? messages : groups
    if ((status === 'Killed' || status === 'RuntimeError') && DEADLINE.test(reason))
      into.get(TIMEOUT)!.push(describe(mutant))
    else
      into.get(RESULTS[status] ?? NOT_RUN)!.push(`${describe(mutant)}${NOT_RUN_BECAUSE[status] ?? ''}`)
  }
  const table = (from: Map<string, string[]>): string[] => ['| result | changes |', '| --- | ---: |', ...[...from].map(([result, names]) => `| ${result} | ${names.length} |`)]
  const lists = (from: Map<string, string[]>, results: Iterable<string>): string[] => [...results].flatMap((result) => {
    const names = from.get(result)!
    return names.length > 0 ? ['', `**${result}**`, '', '```text', ...names, '```'] : []
  })
  const hasMessages = [...messages.values()].some((names) => names.length > 0)
  const messageHeading = ['', '##### Changes only to message text', '', 'Fixed text written straight to stderr. It is not in the counts and lists above, error messages are.']

  if (groups.get(NOT_RUN)!.length + messages.get(NOT_RUN)!.length === mutants.length) {
    const lines = [...lists(groups, [NOT_RUN]), ...hasMessages ? [...messageHeading, ...lists(messages, [NOT_RUN])] : []]
    return { text: lines.join('\n').trim(), unmeasured: missing > 0 ? 'the time was up before any change had a result' : 'no change has a result', incomplete: missing > 0 }
  }

  const lines = [
    `${tests} tests passed on the unchanged code.`,
    '',
    // Up here, because it is about both sections.
    '"Not noticed" means the tests that reach the change passed with it, "not tested at all" means no test reaches it, and "not run" means there is no result.',
    '',
    ...table(groups),
    ...lists(groups, [NOT_NOTICED, NOT_TESTED, NOT_RUN, TIMEOUT]),
  ]
  // Here every result is listed, so that a change set apart by mistake can be found.
  if (hasMessages)
    lines.push(...messageHeading, '', ...table(messages), ...lists(messages, messages.keys()))
  return { text: `${stopped ? 'Stopped when its time was up.\n\n' : ''}${lines.join('\n')}`, incomplete: missing > 0 }
}

// `file:line:column: old → new`, on one line. `sources` are the files before Stryker rewrote them.
function describeIn(cwd: string, sources: Map<string, string>): (mutant: Mutant) => string {
  const short = (text: string): string => {
    const line = text.replace(/\s+/g, ' ')
    return line.length > 80 ? `${line.slice(0, 79)}…` : line
  }
  return ({ fileName, replacement, location: { start, end } }) => {
    const name = relative(cwd, fileName)
    const lines = sources.get(name)!.split('\n').slice(start.line, end.line + 1)
    lines.push(lines.pop()!.slice(0, end.column))
    lines[0] = lines[0]!.slice(start.column)
    return `${name}:${start.line + 1}:${start.column + 1}: ${short(lines.join('\n'))} → ${short(replacement)}`
  }
}

// Runs a command for at most `ms`. SIGTERM lets it clean up, after `grace` more it is killed.
// `stopped` says that the time was up, `interrupted` that this is also what ended the command:
// one that fails by itself at that moment has an exit code or signal of its own.
export async function runFor(command: string, args: string[], options: SpawnOptions, ms: number, grace = 20_000): Promise<{ code: number | null, stopped: boolean, interrupted: boolean }> {
  // A process group of its own, so that nothing it started outlives it.
  const child = spawn(command, args, { ...options, detached: true, stdio: 'inherit' })
  const killGroup = (): void => {
    try {
      process.kill(-child.pid!, 'SIGKILL')
    } catch {
      // Nothing is left of the group.
    }
  }
  const sent: (string | null)[] = []
  let force: ReturnType<typeof setTimeout> | undefined
  const timer = setTimeout(() => {
    sent.push('SIGTERM')
    child.kill('SIGTERM')
    force = setTimeout(() => {
      sent.push('SIGKILL')
      killGroup()
    }, grace)
  }, Math.max(0, ms))
  const { code, signal } = await new Promise<{ code: number | null, signal: string | null }>((done, fail) => {
    child.on('error', fail)
    child.on('exit', (code, signal) => done({ code, signal }))
  }).finally(() => clearTimeout(timer))
  clearTimeout(force)
  killGroup()
  const stopped = sent.length > 0
  // 143 is how a command that cleans up after SIGTERM, such as Stryker, says so.
  return { code, stopped, interrupted: signal === null ? stopped && code === 143 : sent.includes(signal) }
}

// Runs Stryker in the package at `cwd` for at most `ms` and returns the report.
// Working in place, not in Stryker's copy, keeps every path the tests use: the
// workspace links, the native program and files outside the package.
export async function check(cwd: string, mutate: string[], dir: string, ms: number, grace?: number): Promise<Report> {
  mkdirSync(dir, { recursive: true })
  const sources = new Map(mutate.map((m) => m.replace(/:\d+-\d+$/, '')).map((name) => [name, readFileSync(join(cwd, name), 'utf8')]))
  const isMessage = messagesIn(cwd, sources)
  const config = resolve(dir, 'stryker.json')
  const events = resolve(dir, 'events.jsonl')
  writeFileSync(events, '')
  writeFileSync(config, JSON.stringify({
    mutate,
    inPlace: true,
    plugins: [join(TOOLS, 'vitest-runner/dist/src/index.js'), join(TOOLS, 'typescript-checker/dist/src/index.js'), import.meta.filename],
    // Vitest drops types unread, so without this a change that does not build would be tested.
    checkers: ['typescript'],
    testRunner: 'vitest',
    // Runs all tests of the package first, so a file no test imports is "not tested at all" and not an error.
    vitest: { related: false },
    coverageAnalysis: 'perTest',
    // Beyond `ms`, so that Stryker's own limit never makes a slow first run look like a failed one.
    dryRunTimeoutMinutes: ms / 60_000 + 1,
    disableTypeChecks: false,
    reporters: ['events', 'progress-append-only'],
    allowConsoleColors: false,
  }))
  const { code, stopped, interrupted } = await runFor(process.execPath, [join(TOOLS, 'core/bin/stryker.js'), 'run', config], { cwd, env: { ...process.env, MUTATION_EVENTS: events } }, ms, grace)
  // Stryker puts the files back itself, unless it had to be killed.
  for (const [name, text] of sources) {
    if (readFileSync(join(cwd, name), 'utf8') !== text)
      writeFileSync(join(cwd, name), text)
  }
  // An error of its own, such as red tests just before the time was up, stays one.
  if (code !== 0 && !interrupted)
    throw new Error(`Stryker failed with exit code ${code}. Its log says why, most often a test that fails without any change.`)

  return report(readFileSync(events, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l) as Event), stopped, describeIn(cwd, sources), isMessage)
}

// The tools have their own install, but must use the Vitest and TypeScript the package itself uses.
export function checkTools(cwd: string): string {
  const find = (from: string, name: string): string => createRequire(join(realpathSync(from), 'package.json')).resolve(`${name}/package.json`)
  const lines = ([['vitest-runner', 'vitest'], ['typescript-checker', 'typescript']] as const).map(([tool, name]) => {
    const [own, used] = [find(cwd, name), find(join(TOOLS, tool), name)]
    if (own !== used)
      throw new Error(`Stryker would use another ${name} than the package does: ${used} instead of ${own}`)
    return `${name} ${(JSON.parse(readFileSync(own, 'utf8')) as { version: string }).version}`
  })
  return `Stryker uses the package's own ${lines.join(' and ')}.`
}

const fingerprint = (path: string): string => createHash('sha256').update(readFileSync(path)).digest('hex')

// The tests start the copy in the platform package, so that must be what this checkout built.
const BUILT = join(ROOT, 'crates/target/debug/iso4-v8')
const USED = join(ROOT, `packages/iso4-v8-${process.platform}-${process.arch}${process.platform === 'linux' ? '-gnu' : ''}/bin/iso4-v8`)

// Builds that program in at most `ms`, or returns why it is not there.
// Not through pnpm: how that ends after a signal depends on how it was installed.
export async function buildProgram(ms: number, scripts = ['prepare-v8.ts', 'build-native.ts'].map((s) => join(import.meta.dirname, s))): Promise<string | undefined> {
  const end = Date.now() + ms
  for (const script of scripts) {
    const { code, interrupted } = await runFor(process.execPath, [script], { cwd: ROOT }, end - Date.now())
    if (interrupted)
      return 'the time was up before the native program was built'
    if (code !== 0)
      throw new Error(`building the native program failed with exit code ${code}`)
  }
}

export function checkProgram(built = BUILT, used = USED): string {
  if (!existsSync(built) || !existsSync(used) || fingerprint(built) !== fingerprint(used))
    throw new Error('the program the tests start is not the one this checkout built')
  return `The tests start the program built from this checkout, sha256 ${fingerprint(used)}.`
}

function heading({ incomplete, unmeasured }: Omit<Report, 'text'>): string {
  const result = unmeasured ? `nothing was measured, because ${unmeasured}` : `changes no test notices${incomplete ? ' among those tried before the time was up' : ''}`
  return `### TypeScript: ${incomplete ? 'incomplete' : 'complete'}, ${result}`
}

function select(base: string, dir: string): void {
  mkdirSync(dir)
  const started = Date.now()
  const git = execFileSync('git', [...DIFF_ARGS, base, '--', '*.ts'], { cwd: ROOT, maxBuffer: 1024 ** 3 })
  const { ranges, count, skipped } = selectLines(parseDiff(git.toString()), (p) => readFileSync(join(ROOT, p), 'utf8'))

  const lines = [
    `Report only. Checks the lines this PR adds or changes in ${PARTS.map((p) => `\`packages/${p}/src\``).join(' and ')}.`,
    '',
    count > 0 ? `Product lines to check: ${count}.` : 'No product lines to check in this PR.',
  ]
  if (skipped.length > 0)
    lines.push('', 'Skipped:', '', '```text', ...skipped, '```', '', 'Only clear moves are skipped as moved. Where a line may have been moved or edited, it is checked.')
  if (count > 0)
    lines.push('', 'A change that would reach into a line this PR does not change is not made.')
  const text = lines.join('\n')
  writeFileSync(join(dir, 'selection.json'), JSON.stringify({ started, ranges, text }))
  // The first line of the summary says whether the run was complete, so with product lines `run` prints it all.
  if (count > 0)
    process.stdout.write(`${text}\n`)
  else
    print(`${heading({ incomplete: false, unmeasured: 'this PR has no product lines to check' })}\n\n${text}`)

  const output = process.env['GITHUB_OUTPUT']
  if (output)
    appendFileSync(output, `product_lines=${count}\nnative=${'iso4-sandbox' in ranges}\n`)
}

// Checks one package after the other until `deadline`. `checkPart` gets the
// milliseconds it may use. After an error the rest does not start.
export async function runParts(parts: string[], deadline: number, checkPart: (part: string, ms: number) => Promise<Report>): Promise<{ heading: string, text: string, broken: boolean }> {
  const sections: string[] = []
  const reasons = new Set<string>()
  let [measured, incomplete] = [false, false]
  let broken: string | undefined
  for (const [i, part] of parts.entries()) {
    // What a part leaves over goes to the next one.
    const ms = (deadline - Date.now()) / (parts.length - i)
    let result: Report
    if (broken !== undefined) {
      result = { text: '', unmeasured: 'the run broke before it', incomplete: true }
    } else if (ms <= 0) {
      result = { text: '', unmeasured: 'the time was up before it could start', incomplete: true }
    } else {
      try {
        result = await checkPart(part, ms)
      } catch (error) {
        broken = (error as Error).message
        result = { text: '', unmeasured: broken, incomplete: true }
      }
    }
    const { text, unmeasured } = result
    incomplete ||= result.incomplete
    if (unmeasured === undefined)
      measured = true
    else
      reasons.add(unmeasured)
    sections.push([`#### \`packages/${part}\``, ...unmeasured === undefined ? [] : [`${unmeasured === broken ? 'Broken' : 'Not run'}: ${unmeasured}`], ...text ? [text] : []].join('\n\n'))
  }
  return {
    heading: broken === undefined ? heading({ incomplete, unmeasured: measured ? undefined : [...reasons].join(', and ') }) : `### TypeScript: broken${measured ? '' : ', nothing was measured'}: ${broken}`,
    text: sections.join('\n\n'),
    broken: broken !== undefined,
  }
}

async function checkPackage(part: string, ranges: string[], dir: string, ms: number): Promise<Report> {
  const end = Date.now() + ms
  const cwd = join(ROOT, 'packages', part)
  const facts = [checkTools(cwd)]
  if (part === 'iso4-sandbox') {
    const unmeasured = await buildProgram(ms)
    if (unmeasured !== undefined)
      return { text: '', unmeasured, incomplete: true }
    facts.push(checkProgram())
  }
  const result = await check(cwd, ranges, dir, end - Date.now())
  return result.unmeasured === undefined ? { ...result, text: [...facts, result.text].join('\n\n') } : result
}

if (import.meta.main) {
  const [command, first, second] = process.argv.slice(2)
  if (command === 'select' && first && second) {
    select(first, second)
  } else if (command === 'run' && first && Number(second) > 0) {
    const { started, ranges, text: selection } = JSON.parse(readFileSync(join(first, 'selection.json'), 'utf8')) as { started: number, ranges: Selection['ranges'], text: string }
    const result = await runParts(PARTS.filter((p) => p in ranges), started + Number(second) * 60_000, (part, ms) => checkPackage(part, ranges[part]!, join(first, part), ms))
    print([result.heading, selection, result.text].join('\n\n'))
    process.exitCode = result.broken ? 1 : 0
  } else {
    console.error('usage: mutation-typescript.ts select <base commit> <new directory> | run <same directory> <minutes since select>')
    process.exit(1)
  }
}
