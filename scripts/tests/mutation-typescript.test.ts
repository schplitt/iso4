/* eslint no-template-curly-in-string: off -- many strings here are source code */
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import process from 'node:process'
import { afterAll, afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import type { AddedLines, Report } from '../mutation-rust.js'
import { parseDiff } from '../mutation-rust.js'
import type { Event, Mutant } from '../mutation-typescript.js'
import { buildProgram, check, checkProgram, checkTools, lineKinds, messageTexts, report, runFor, runParts, selectLines, strykerPlugins } from '../mutation-typescript.js'

const ROOT = resolve(import.meta.dirname, '../..')
const added = (lines: number[], moved: number[] = []): AddedLines => ({ lines, moved: new Set(moved) })

function select(path: string, source: string[], lines: AddedLines): ReturnType<typeof selectLines> {
  return selectLines(new Map([[path, lines]]), () => source.join('\n'))
}

const comments = (source: string[]): number[] => lineKinds(source.join('\n')).flatMap((kind, i) => kind === 'comments' ? [i + 1] : [])

test('comment lines: a leading * is only a comment inside a block', () => {
  expect(comments([
    '/**',
    ' * text',
    ' */',
    'const a = b',
    '  * c // why',
    '// line',
    '/* one line */',
    '/* before */ code()',
    '/* two',
    'lines */ code()',
    '/* a */ /* b */ // c',
  ])).toEqual([1, 2, 3, 6, 7, 9, 11])
})

test('comment lines: a block opened after code goes on, text in templates, strings and patterns opens none', () => {
  expect(comments([
    'const a = 1 /* why',
    'more ` why',
    '',
    'end */',
    'const b = `/*`',
    'c()',
    'const d = `',
    '// text',
    '',
    `/* text \${e(\`/*\`)}`,
    '`',
    'const f = [\'/*\', /[/*]/, /\\/\\//]',
    'g() // `',
    'h()',
  ])).toEqual([2, 3, 4])
})

test('a comment inside a template expression ends with the expression', () => {
  const source = ['export const a = `x ${', '  // actual comment', '  1', '}', `// text \${2 + 3}`, '`']
  expect(lineKinds(source.join('\n'))).toEqual(['product', 'comments', 'product', 'product', 'product', 'product'])
  expect(select('packages/iso4-fetch/src/a.ts', source, added([2, 5]))).toMatchObject({ ranges: { 'iso4-fetch': ['src/a.ts:2-2', 'src/a.ts:5-5'] }, count: 1 })
})

test('lines are counted as in the diff', () => {
  expect(lineKinds('const a = \'\u2028\'\n// why\r\nb()\n')).toEqual(['product', 'comments', 'product', 'comments'])
})

test('types: one line can hold more than the type', () => {
  expect(lineKinds([
    'type A = 1',
    '(b)()',
    'function f(',
    '  a: A,',
    '  // why',
    '): void',
    'function f() {}',
    'type C = 1; c()',
  ].join('\n'))).toEqual(['types', 'product', 'types', 'types', 'comments', 'types', 'product', 'product'])
})

describe('tests inside a source file', () => {
  test('a guard written in a template or comment is none', () => {
    expect(lineKinds([
      'const a = `',
      'if (import.meta.vitest) {',
      '`',
      '/*',
      'if (import.meta.vitest) {',
      '*/',
      'export const b = 1 < 2',
    ].join('\n'))).toEqual(['product', 'product', 'product', 'comments', 'comments', 'comments', 'product'])
  })

  test('only the block is a test, its else is product', () => {
    expect(lineKinds([
      'if (import.meta.vitest) {',
      '  // why',
      '  if (a) {',
      '    b()',
      '  } else {',
      '    c()',
      '  }',
      '} else {',
      '  d()',
      '}',
      'e()',
    ].join('\n'))).toEqual([...Array.from({ length: 7 }, () => 'tests'), 'product', 'product', 'product', 'product'])
  })

  test('its shape does not matter, and a line shared with product code is product', () => {
    expect(lineKinds([
      '  if (import.meta.vitest)',
      '    a()',
      'if (import.meta.vitest) { b() }',
      'c(); if (import.meta.vitest) {',
      '  d()',
      '} e()',
      'if (!import.meta.vitest) {',
      '  f()',
      '}',
    ].join('\n'))).toEqual(['tests', 'tests', 'tests', 'product', 'tests', 'product', 'product', 'product', 'product'])
  })
})

describe('selectLines', () => {
  const source = [
    'import type { A } from \'./a.js\'',
    'interface B {',
    '  a: A',
    '}',
    'export function f(',
    '  // why',
    '  b: B,',
    '): boolean {',
    '  return b.a < 2',
    '}',
    'export const g = 1',
  ]

  test('keeps product lines with the comments between them and names what it skips', () => {
    expect(select('packages/iso4-fetch/src/a/b.ts', source, added([1, 3, 5, 6, 7, 8, 9, 11], [11]))).toEqual({
      ranges: { 'iso4-fetch': ['src/a/b.ts:1-1', 'src/a/b.ts:3-3', 'src/a/b.ts:5-9'] },
      count: 4,
      skipped: [
        'packages/iso4-fetch/src/a/b.ts: 1 line, comments or blank',
        'packages/iso4-fetch/src/a/b.ts: 2 lines, types',
        'packages/iso4-fetch/src/a/b.ts: 1 line, moved',
      ],
    })
  })

  test('only types and comments leave nothing to check', () => {
    expect(select('packages/iso4-sandbox/src/types.ts', source, added([1, 2, 3, 4, 6]))).toMatchObject({ ranges: {}, count: 0 })
  })

  test('a moved line splits the range, so no change can reach over it', () => {
    expect(select('packages/iso4-fetch/src/a.ts', ['a()', 'b()', 'c()'], added([1, 2, 3], [2])).ranges)
      .toEqual({ 'iso4-fetch': ['src/a.ts:1-1', 'src/a.ts:3-3'] })
  })

  test.each([
    ['scripts/a.ts', 'in a part this job does not check'],
    ['packages/iso4-v8-linux-x64-gnu/src/a.ts', 'in a part this job does not check'],
    ['packages/iso4-sandbox/tests/a.test.ts', 'tests or other code outside the product'],
    ['packages/iso4-sandbox/src/a.test.ts', 'tests or other code outside the product'],
    ['packages/iso4-sandbox/src/tests/a.ts', 'tests or other code outside the product'],
    ['packages/iso4-sandbox/bench/a.ts', 'tests or other code outside the product'],
    ['packages/iso4-sandbox/tsdown.config.ts', 'tests or other code outside the product'],
  ])('skips %s', (path, reason) => {
    expect(select(path, ['a()'], added([1]))).toEqual({ ranges: {}, count: 0, skipped: [`${path}: 1 line, ${reason}`] })
  })

  test('skips generated files and refuses names that are patterns', () => {
    expect(select('packages/iso4-fetch/src/a.ts', ['// @generated', 'a()'], added([2])).skipped)
      .toEqual(['packages/iso4-fetch/src/a.ts: 1 line, generated'])
    expect(() => select('packages/iso4-fetch/src/[a].ts', ['a()'], added([1]))).toThrow('cannot check a file with this name')
  })

  test('code after a template that holds the start of a comment is checked', () => {
    expect(select('packages/iso4-fetch/src/a.ts', ['const accept = `*/*, text/*`', 'export const a = 1 < 2'], added([2])))
      .toEqual({ ranges: { 'iso4-fetch': ['src/a.ts:2-2'] }, count: 1, skipped: [] })
  })

  test('tests inside a source file are skipped and end the range', () => {
    const inline = ['a()', 'if (import.meta.vitest) {', '  test(\'a\', () => {', '  })', '}', 'b()']
    expect(select('packages/iso4-fetch/src/a.ts', inline, added([1, 2, 3, 4, 5, 6])))
      .toEqual({ ranges: { 'iso4-fetch': ['src/a.ts:1-1', 'src/a.ts:6-6'] }, count: 2, skipped: ['packages/iso4-fetch/src/a.ts: 4 lines, tests'] })
  })

  test('a line that only leaves a block again does not show a move', () => {
    const diff = [
      'diff --git a/a.ts b/a.ts',
      '--- a/a.ts',
      '+++ b/a.ts',
      '@@ -1 +0,0 @@',
      '-  } finally {',
      '@@ -9,0 +9 @@',
      '+  } finally {',
    ].join('\n')
    expect(parseDiff(diff).get('a.ts')).toEqual(added([9]))
  })
})

describe('message text', () => {
  // The source text at each place found, in the order of the source.
  const found = (code: string): string[] => [...messageTexts(code)].map((place) => {
    const [line, column, , end] = place.split(/[:-]/).map(Number)
    return code.split('\n')[line!]!.slice(column, end)
  })
  const node = 'import process from \'node:process\'\n'

  test.each([
    ['process.stderr.write(\'it failed\\n\')', ['\'it failed\\n\'']],
    ['process.stderr.write(`failed`)', ['`failed`']],
    ['process.stderr.write(\'\\u2028 one\' + (\' two\' + a))', ['\'\\u2028 one\'', '\' two\'']],
    ['process.stderr.write(kind === \'a b\' ? \'one\' : \'two\')', ['\'one\'', '\'two\'']],
    ['process.stderr.write(`got ${a} ` + `and stopped`)', ['`and stopped`']],
    // Next to a code or to an unknown value, but no part of one.
    ['process.stderr.write(\'V8 failed: \' + code + \', stopped\')', ['\'V8 failed: \'', '\', stopped\'']],
    ['process.stderr.write(\'got \' + \'ERR_\' + \'ABORTED\' + \' here\')', ['\'got \'', '\' here\'']],
    ['process.stderr.write(`got ${a}: ` + \'V8 failed\')', ['\'V8 failed\'']],
    // Other uses of the process leave its stderr alone.
    ['process.once(\'exit\', stop)\nif (process.env[\'A\'])\n  process.stderr.write(\'one\')\nprocess.stderr.write(`${a}`)', ['\'one\'']],
  ])('is found in %j', (code, texts) => {
    expect(found(node + code)).toEqual(texts)
  })

  test.each([
    ['an error code', 'process.stderr.write(\'ERR_ABORTED by host\')'],
    ['a code of the system', 'process.stderr.write(\'got ENOENT here\')'],
    ['a code with a digit', 'process.stderr.write(\'got E2BIG here\')'],
    ['a code in two parts', 'process.stderr.write(\'ERR_\' + \'ABORTED\')'],
    ['a code of the system in two parts', 'process.stderr.write(\'E\' + \'NOENT\')'],
    ['a code with a digit in two parts', 'process.stderr.write(\'E2\' + \'BIG\')'],
    ['a code in nested parts', 'process.stderr.write(\'got E\' + (\'NO\' + (\'\' + `ENT here`)))'],
    ['a code that depends on a condition', 'process.stderr.write(\'ERR_\' + (a ? \'ABORTED\' : \'TIMEOUT\'))'],
    ['a code with an unknown part', 'process.stderr.write(\'got ERR_\' + name + \'_FAILED\')'],
    ['a code that goes on in a template', 'process.stderr.write(\'got ERR_\' + `ABORTED by ${name}`)'],
    ['a template that reads a property', 'process.stderr.write(`it failed: ${options.reason}`)'],
    ['a template that converts a value', 'process.stderr.write(`it failed: ${String(reason)}`)'],
    ['a template with the code of an error', 'process.stderr.write(`it failed: ${error[\'code\']}`)'],
    ['a string inside a template with values', 'process.stderr.write(`got ${a ? \'one\' : b}`)'],
    ['a fallback', 'process.stderr.write(reason || \'no reason given\')'],
    ['an argument of a call', 'process.stderr.write(format(\'some text\'))'],
    ['a variable', 'const text = \'some text\'\nprocess.stderr.write(text)'],
    ['one of several arguments', 'process.stderr.write(\'some text\', \'utf8\')'],
    ['a write whose result is used', 'const done = process.stderr.write(\'some text\')'],
    ['written to stdout', 'process.stdout.write(\'some text\')'],
    ['any other call', 'report(\'some text\')'],
    ['a second process', 'function f(process: P) { process.stderr.write(\'some text\') }'],
  ])('is not %s', (_, code) => {
    expect(found(node + code)).toEqual([])
  })

  test.each([
    ['no import', ''],
    ['another module', 'import process from \'./process.js\'\n'],
    ['a named import', 'import { process } from \'node:process\'\n'],
  ])('is not written by a process from %s', (_, start) => {
    expect(found(`${start}process.stderr.write('some text')`)).toEqual([])
  })

  test.each([
    'process.stderr.write = send',
    'process.stderr.write ||= send',
    'process.stderr[\'write\'] = send',
    'process[\'stderr\'].write = send',
    '(process as any).stderr.write = send',
    'process.stderr = other',
    'globalThis.process.stderr.write = send',
    'globalThis[\'process\'].stderr.write = send',
    '({ write: process.stderr.write } = other)',
    'Object.assign(process.stderr, { write: send })',
    'Object.defineProperty(process, \'stderr\', { value: other })',
    'const { stderr } = process\nstderr.write = send',
    'const err = process.stderr\nerr.write = send',
    'import { stderr } from \'node:process\'\nstderr.write = send',
    'import * as all from \'process\'\nall.stderr.write = send',
  ])('is not found in a file that can replace the write: %j', (change) => {
    const write = 'process.stderr.write(\'some text\')'
    expect(found(`${node}${change}\n${write}`)).toEqual([])
    expect(found(`${node}${write}\n${change}`)).toEqual([])
  })

  // Each reads the text in a way that decides something.
  test.each([
    'const text = e.message; if (text === \'some text\') stop()',
    'const { message: text } = e; if (text[0] === \'s\') stop()',
    'if (e.message) stop()',
    'if (e.message.length > 0) stop()',
    'if (String(e) === \'Error: some text\') stop()',
    'if (e.toString().includes(\'some\')) stop()',
  ])('is not an error message, which code can read: %s', (reader) => {
    expect(found(`${node}try { throw new Error('some text') } catch (e) { ${reader} }`)).toEqual([])
  })
})

describe('report', () => {
  const mutant = (id: string): Mutant => ({ id, fileName: id, mutatorName: '', replacement: '', location: { start: { line: 0, column: 0 }, end: { line: 0, column: 0 } } })
  const statuses = ['Killed', 'Survived', 'NoCoverage', 'CompileError', 'Timeout', 'RuntimeError', 'Ignored']
  const plan: Event[] = [{ tests: 3 }, { mutants: [...statuses, 'never'].map(mutant) }]
  const all = [...plan, ...statuses.map((status) => ({ id: status, status }))]
  const full = (events: Event[], stopped: boolean): Report => report(events, stopped, (m) => m.id)
  const text = (events: Event[], stopped: boolean): string => full(events, stopped).text

  test('only a failed test counts as noticed', () => {
    const out = text(all, true)
    expect(out).toContain([
      '| noticed by a test | 1 |',
      '| not noticed | 1 |',
      '| not tested at all | 1 |',
      '| not run | 3 |',
      '| does not build | 1 |',
      '| out of time | 1 |',
    ].join('\n'))
    expect(out).toContain('**not tested at all**\n\n```text\nNoCoverage\n```')
    expect(out).toContain('**not run**\n\n```text\nRuntimeError (broke the test run outside a test)\nIgnored (switched off by a comment in the code)\nnever\n```')
    expect(out).not.toContain('Killed')
  })

  test('changes only to message text have counts and lists of their own, for every result', () => {
    const { text } = report([
      { tests: 3 },
      { mutants: [...statuses, 'never'].flatMap((s) => [mutant(s), mutant(`text ${s}`)]) },
      ...statuses.flatMap((status) => [{ id: status, status }, { id: `text ${status}`, status }]),
    ], true, (m) => m.id, (m) => m.id.startsWith('text'))
    const [main, messages] = text.split('##### Changes only to message text')
    // It explains the results of both, so it comes before either.
    expect(text.indexOf('"Not noticed" means')).toBeLessThan(text.indexOf('| result |'))
    expect(main).toContain('"Not noticed" means')
    const counts = [
      '| noticed by a test | 1 |',
      '| not noticed | 1 |',
      '| not tested at all | 1 |',
      '| not run | 3 |',
      '| does not build | 1 |',
      '| out of time | 1 |',
    ].join('\n')
    expect(main).toContain(counts)
    expect(main).toContain('**not noticed**\n\n```text\nSurvived\n```')
    expect(main).not.toContain('text Survived')
    expect(messages).toContain(counts)
    for (const [result, names] of [
      ['noticed by a test', 'text Killed'],
      ['not noticed', 'text Survived'],
      ['not tested at all', 'text NoCoverage'],
      ['not run', 'text RuntimeError (broke the test run outside a test)\ntext Ignored (switched off by a comment in the code)\ntext never'],
      ['does not build', 'text CompileError'],
      ['out of time', 'text Timeout'],
    ])
      expect(messages).toContain(`**${result}**\n\n\`\`\`text\n${names}\n\`\`\``)
  })

  test('without any result, message text is still listed apart', () => {
    expect(report([{ tests: 1 }, { mutants: [mutant('a'), mutant('b')] }], true, (m) => m.id, (m) => m.id === 'b')).toEqual({
      text: '**not run**\n\n```text\na\n```\n\n##### Changes only to message text\n\nFixed text written straight to stderr. It is not in the counts and lists above, error messages are.\n\n**not run**\n\n```text\nb\n```',
      unmeasured: 'the time was up before any change had a result',
      incomplete: true,
    })
  })

  test('complete means that every change was tried', () => {
    expect(full(all, true).incomplete).toBe(true)
    expect(report([plan[0]!, { mutants: statuses.map(mutant) }, ...all.slice(2)], true, (m) => m.id).incomplete).toBe(false)
    expect(report([{ tests: 1 }, { mutants: [] }], false, (m) => m.id)).toMatchObject({ unmeasured: 'there is nothing to change inside these lines', incomplete: false })
  })

  test('without message text there is no section for it', () => {
    expect(text(all, true)).not.toContain('message text')
  })

  test('an unknown result is not run', () => {
    expect(text([{ tests: 1 }, { mutants: [mutant('a'), mutant('b')] }, { id: 'a', status: 'New' }, { id: 'b', status: 'Killed' }], false)).toContain('| not run | 1 |')
  })

  const deadline = (what: string): string => `${what} timed out in 5000ms.\nIf this is a long-running ${what.toLowerCase()}, pass a timeout value as the last argument or configure it globally with "x".`
  test.each([
    ['Killed', deadline('Test'), 'out of time'],
    ['Killed', deadline('Hook'), 'out of time'],
    ['Killed', deadline('Test').replace('5000', '0.5'), 'out of time'],
    ['Killed', deadline('Hook').replace('5000', '1.5e-7'), 'out of time'],
    ['Killed', 'The teardown phase of "aroundAll" hook timed out after 0.5ms.', 'out of time'],
    ['Killed', 'The setup phase of "aroundEach" hook timed out after 10ms.', 'out of time'],
    ['RuntimeError', `An error occurred outside of a test run: a.test.ts: ${deadline('Hook')}`, 'out of time'],
    ['Killed', 'expected true to be false // Object.is equality', 'noticed by a test'],
    ['Killed', 'expected \'the call timed out\' to be \'Test timed out in 5ms\'', 'noticed by a test'],
    ['Killed', 'expected \'Test timed out in 0.5ms.\' to be undefined', 'noticed by a test'],
  ])('%s because of %j is %s', (status, reason, result) => {
    expect(text([{ tests: 1 }, { mutants: [mutant('a')] }, { id: 'a', status, reason }], false)).toContain(`| ${result} | 1 |`)
  })

  test('fails when results and list do not match', () => {
    expect(() => text(all, false)).toThrow('1 changes have no result')
    expect(() => text([...plan, { id: 'other', status: 'Killed' }], true)).toThrow('do not match')
  })

  test('fails when no test passed on the unchanged code, or the run ended without telling', () => {
    expect(() => text([{ tests: 0 }, { mutants: [] }], true)).toThrow('no test passed on the unchanged code')
    expect(() => text([], false)).toThrow('no test passed on the unchanged code')
    expect(() => text([{ tests: 3 }], false)).toThrow('no list of changes')
  })

  test.each([
    ['the tests finished on the unchanged code', []],
    ['the changes were listed', [{ tests: 3 }]],
    ['any change had a result', [{ tests: 3 }, { mutants: [mutant('a')] }]],
  ] satisfies [string, Event[]][])('stopped before %s: nothing was measured', (why, events) => {
    const { unmeasured, text, incomplete } = full(events, true)
    expect(incomplete).toBe(true)
    expect(unmeasured).toBe(`the time was up before ${why}`)
    expect(text).not.toMatch(/noticed|passed/)
  })

  test('only passed tests are counted on the unchanged code', () => {
    const dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
    try {
      vi.stubEnv('MUTATION_EVENTS', join(dir, 'events'))
      const { onDryRunCompleted } = strykerPlugins[0]!.factory()
      onDryRunCompleted({ result: { tests: [{ status: 0 }, { status: 2 }, { status: 2 }] } })
      onDryRunCompleted({ result: { tests: [{ status: 2 }] } })
      expect(readFileSync(join(dir, 'events'), 'utf8')).toBe('{"tests":1}\n{"tests":0}\n')
    } finally {
      vi.unstubAllEnvs()
      rmSync(dir, { recursive: true })
    }
  })
})

describe('runParts', () => {
  const later = (): number => Date.now() + 60_000
  const done: Report = { text: 'results', incomplete: false }
  const timeUp: Report = { text: '', unmeasured: 'the time was up before the native program was built', incomplete: true }

  test('keeps the results of a package when the next one runs out of time', async () => {
    expect(await runParts(['iso4-fetch', 'iso4-sandbox'], later(), async (part) => part === 'iso4-fetch' ? done : timeUp)).toEqual({
      heading: '### TypeScript: incomplete, changes no test notices among those tried before the time was up',
      text: '#### `packages/iso4-fetch`\n\nresults\n\n#### `packages/iso4-sandbox`\n\nNot run: the time was up before the native program was built',
      broken: false,
    })
  })

  test('says first whether the run was complete', async () => {
    const partly = { text: 'results', incomplete: true }
    const nothing = { text: '', unmeasured: 'there is nothing to change inside these lines', incomplete: false }
    const first = async (...reports: Report[]): Promise<string> => (await runParts(['a', 'b'], later(), async (part) => reports[part === 'a' ? 0 : 1]!)).heading
    expect(await first(done, nothing)).toBe('### TypeScript: complete, changes no test notices')
    expect(await first(partly, done)).toBe('### TypeScript: incomplete, changes no test notices among those tried before the time was up')
    expect(await first(nothing, nothing)).toBe('### TypeScript: complete, nothing was measured, because there is nothing to change inside these lines')
  })

  test('says first that nothing was measured, and is not broken', async () => {
    expect(await runParts(['iso4-sandbox'], later(), async () => timeUp)).toMatchObject({
      heading: '### TypeScript: incomplete, nothing was measured, because the time was up before the native program was built',
      broken: false,
    })
  })

  test('starts no package when the time is spent', async () => {
    const checkPart = vi.fn(async () => done)
    expect(await runParts(['iso4-fetch', 'iso4-sandbox'], Date.now(), checkPart)).toMatchObject({
      heading: '### TypeScript: incomplete, nothing was measured, because the time was up before it could start',
      broken: false,
    })
    // The first package used up everything.
    const end = Date.now() + 50
    const { text } = await runParts(['iso4-fetch', 'iso4-sandbox'], end, async (part) => {
      expect(part).toBe('iso4-fetch')
      await vi.waitUntil(() => Date.now() > end)
      return done
    })
    expect(text).toContain('results\n\n#### `packages/iso4-sandbox`\n\nNot run: the time was up before it could start')
    expect(checkPart).not.toHaveBeenCalled()
  })

  test('an error is broken, keeps earlier results and starts nothing more', async () => {
    const fails = async (part: string): Promise<Report> => {
      if (part === 'b')
        throw new Error('red tests')
      return done
    }
    expect(await runParts(['a', 'b', 'c'], later(), fails)).toEqual({
      heading: '### TypeScript: broken: red tests',
      text: '#### `packages/a`\n\nresults\n\n#### `packages/b`\n\nBroken: red tests\n\n#### `packages/c`\n\nNot run: the run broke before it',
      broken: true,
    })
    expect(await runParts(['b'], later(), fails)).toMatchObject({ heading: '### TypeScript: broken, nothing was measured: red tests', broken: true })
  })
})

describe('a command that ends when its time is up', () => {
  const dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
  afterAll(() => rmSync(dir, { recursive: true }))
  const script = (name: string, onSignal: string): string => {
    const path = join(dir, `${name}.mjs`)
    writeFileSync(path, `${onSignal}\nsetInterval(() => {}, 1000)`)
    return path
  }
  const waits = script('waits', '')
  const failsThen = script('fails', 'process.on(\'SIGTERM\', () => process.exit(1))')
  const cleansUp = script('cleans-up', 'process.on(\'SIGTERM\', () => process.exit(143))')
  const ignores = script('ignores', 'process.on(\'SIGTERM\', () => {})')
  const crashes = script('crashes', 'process.on(\'SIGTERM\', () => process.kill(process.pid, \'SIGKILL\'))')

  // The time must be enough for Node to start and set the handler.
  test.concurrent.each([
    ['ends by the signal', waits, { code: null, stopped: true, interrupted: true }],
    ['cleans up first', cleansUp, { code: 143, stopped: true, interrupted: true }],
    ['has to be killed', ignores, { code: null, stopped: true, interrupted: true }],
    ['fails by itself', failsThen, { code: 1, stopped: true, interrupted: false }],
    ['is killed by something else', crashes, { code: null, stopped: true, interrupted: false }],
  ])('%s', async (_, path, result) => {
    expect(await runFor(process.execPath, [path], {}, 3000, path === ignores ? 200 : 20_000)).toEqual(result)
  }, 30_000)

  test.concurrent('a build is only out of time when that ended it', async () => {
    const [passes, fails] = [join(dir, 'passes.mjs'), join(dir, 'fails-now.mjs')]
    writeFileSync(passes, '')
    writeFileSync(fails, 'process.exit(101)')
    await Promise.all([
      expect(buildProgram(20_000, [passes, passes])).resolves.toBeUndefined(),
      expect(buildProgram(3000, [passes, waits])).resolves.toBe('the time was up before the native program was built'),
      expect(buildProgram(3000, [failsThen])).rejects.toThrow('failed with exit code 1'),
      expect(buildProgram(20_000, [fails, waits])).rejects.toThrow('failed with exit code 101'),
    ])
  }, 30_000)
})

test('the program the tests start must be the one that was built', () => {
  const dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
  try {
    const [built, used] = [join(dir, 'built'), join(dir, 'used')]
    writeFileSync(built, 'new')
    expect(() => checkProgram(built, used)).toThrow('not the one this checkout built')
    writeFileSync(used, 'old')
    expect(() => checkProgram(built, used)).toThrow('not the one this checkout built')
    writeFileSync(used, 'new')
    expect(checkProgram(built, used)).toMatch(/sha256 [\da-f]{64}\./)
  } finally {
    rmSync(dir, { recursive: true })
  }
})

// Runs the real Stryker on a small package laid out like the ones in `packages/`.
// Needs `pnpm --dir scripts/mutation-tools install`, which only the TypeScript job does.
describe.skipIf(!existsSync(join(ROOT, 'scripts/mutation-tools/node_modules')))('check', () => {
  const source = [
    'export function atMost(value: number, max: number): boolean {',
    '  return value <= max',
    '}',
    'export function area(width: number, height: number): number {',
    '  return width * height',
    '}',
    'export function unused(value: number): number {',
    '  return value + 1',
    '}',
    'export function mode(): \'on\' | \'off\' {',
    '  return \'on\'',
    '}',
    'export function untouched(value: number): number {',
    '  const next = value + 1',
    '  return next',
    '}',
  ].join('\n')
  const tests = (assertion: string): string => `
    import { expect, test } from 'vitest'
    import { area, atMost, mode, untouched } from '../src/index.js'
    test('atMost', () => { ${assertion} })
    test('others', () => {
      area(2, 3)
      expect(mode()).toBe('on')
      expect(untouched(1)).toBe(2)
    })
  `
  const asserted = 'expect([atMost(1, 2), atMost(2, 2), atMost(3, 2)]).toEqual([true, true, false])'
  let dir: string

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
    for (const name of ['src', 'tests'])
      mkdirSync(join(dir, 'package', name), { recursive: true })
    symlinkSync(join(ROOT, 'node_modules'), join(dir, 'package/node_modules'))
    cpSync(join(ROOT, 'packages/iso4-fetch/tsconfig.json'), join(dir, 'package/tsconfig.json'))
    writeFileSync(join(dir, 'package/package.json'), '{ "type": "module" }')
    writeFileSync(join(dir, 'package/src/index.ts'), source)
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  const run = async (test: string, ms = 100_000, grace?: number): Promise<Report> => {
    writeFileSync(join(dir, 'package/tests/index.test.ts'), test)
    return check(join(dir, 'package'), ['src/index.ts:2-2', 'src/index.ts:5-5', 'src/index.ts:8-8', 'src/index.ts:11-11', 'src/index.ts:14-14'], join(dir, 'out'), ms, grace)
  }
  const unchanged = (): void => expect(readFileSync(join(dir, 'package/src/index.ts'), 'utf8')).toBe(source)

  test('uses the Vitest and TypeScript of the packages', () => {
    for (const part of ['iso4-fetch', 'iso4-sandbox'])
      expect(checkTools(join(ROOT, 'packages', part))).toMatch(/vitest \d+\.\S+ and typescript \d+\./)
  })

  test('ordinary imports run the changed source, and an assertion decides what is noticed', async () => {
    const { text: withAssertion } = await run(tests(asserted))
    unchanged()
    expect(withAssertion).toContain([
      '| noticed by a test | 5 |',
      '| not noticed | 1 |',
      '| not tested at all | 1 |',
      '| not run | 0 |',
      '| does not build | 1 |',
      '| out of time | 0 |',
    ].join('\n'))
    expect(withAssertion).toContain('**not noticed**\n\n```text\nsrc/index.ts:5:10: width * height → width / height\n```')
    expect(withAssertion).toContain('**not tested at all**\n\n```text\nsrc/index.ts:8:10: value + 1 → value - 1\n```')

    // The call stays, so its changes are reached but no longer noticed.
    const { text: withoutAssertion } = await run(tests('atMost(1, 2)'))
    unchanged()
    expect(withoutAssertion).toContain('| noticed by a test | 1 |\n| not noticed | 5 |')
    expect(withoutAssertion).toContain('src/index.ts:2:10: value <= max → value < max\n')
  }, 200_000)

  test('sets apart the changes to message text, noticed only by a test of the text', async () => {
    // The tsconfig copied here comes without the types of Node.
    writeFileSync(join(dir, 'package/src/node.d.ts'), 'declare module \'node:process\' {\n  const process: { stderr: { write: (text: string) => boolean } }\n  export default process\n}\n')
    writeFileSync(join(dir, 'package/src/index.ts'), [
      'import process from \'node:process\'',
      'export function check(kind: string): void {',
      '  if (kind !== \'bad\')',
      '    return',
      '  process.stderr.write(\'cannot use this\')',
      '  throw new Error(\'not usable\')',
      '}',
    ].join('\n'))
    const only = async (test: string): Promise<string[]> => {
      writeFileSync(join(dir, 'package/tests/index.test.ts'), `
        import process from 'node:process'
        import { expect, test, vi } from 'vitest'
        import { check } from '../src/index.js'
        test('check', () => {
          const write = vi.spyOn(process.stderr, 'write').mockReturnValue(true)
          check('good')
          expect(write).not.toHaveBeenCalled()
          expect(() => check('bad')).toThrow()
          ${test}
        })
      `)
      return (await check(join(dir, 'package'), ['src/index.ts:3-6'], join(dir, 'out'), 100_000)).text.split('##### Changes only to message text')
    }
    const change = 'src/index.ts:5:24: \'cannot use this\' → ""'

    const [main, messages] = await only('expect(write).toHaveBeenCalledWith(\'cannot use this\')')
    expect(messages).toContain(`**noticed by a test**\n\n\`\`\`text\n${change}\n\`\`\``)
    // The message of the error stays with the other changes.
    expect(main).toContain('**not noticed**\n\n```text\nsrc/index.ts:6:19: \'not usable\' → ""\n```')

    const [mainWithout, messagesWithout] = await only('')
    expect(messagesWithout).toContain(`**not noticed**\n\n\`\`\`text\n${change}\n\`\`\``)
    expect(mainWithout).toBe(main)
  }, 300_000)

  test('is broken when a test fails without any change', async () => {
    await expect(run(tests('expect(atMost(3, 2)).toBe(true)'))).rejects.toThrow('Stryker failed with exit code 1')
    unchanged()
  }, 100_000)

  test('is broken when every test is skipped', async () => {
    await expect(run('import { test } from \'vitest\'\ntest(\'skips itself\', ({ skip }) => skip())')).rejects.toThrow('no test passed on the unchanged code')
    unchanged()
  }, 100_000)

  test('a change that only runs into the time limit of Vitest is out of time', async () => {
    const { text } = await run(`
      import { expect, test } from 'vitest'
      import { area } from '../src/index.js'
      test('area', () => area(2, 3) === 6 ? undefined : new Promise(() => {}), 200.5)
    `)
    unchanged()
    expect(text).toContain('| noticed by a test | 0 |')
    expect(text).toContain('**out of time**\n\n```text\nsrc/index.ts:5:10: width * height → width / height\n```')
  }, 100_000)

  test('stopped before the tests passed on the unchanged code, nothing was measured', async () => {
    expect(await run(tests('return new Promise(() => {})').replace(') })', ') }, 60_000)'), 6000)).toEqual({ text: '', unmeasured: 'the time was up before the tests finished on the unchanged code', incomplete: true })
    unchanged()
  }, 100_000)

  // The first change stops the whole of Stryker, so it cannot react to SIGTERM and put the source back.
  test('killed by force, it still names changes by the original source and puts it back', async () => {
    const { text } = await run(`
      import { execSync } from 'node:child_process'
      import { test } from 'vitest'
      import { area } from '../src/index.js'
      test('area', () => {
        if (area(2, 3) !== 6)
          process.kill(Number(execSync('ps -o pgid= -p ' + process.pid)), 'SIGSTOP')
      })
    `, 15_000, 500)
    expect(text).toContain('src/index.ts:5:10: width * height → width / height\n')
    unchanged()
  }, 100_000)
})
