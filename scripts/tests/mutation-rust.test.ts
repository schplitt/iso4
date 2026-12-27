import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { AddedLines, Mutant, Outcome } from '../mutation-rust.js'
import { DIFF_ARGS, parseDiff, readOutcomes, report, selectLines, splitByDiff, testLines } from '../mutation-rust.js'

const added = (lines: number[], moved: number[] = []): AddedLines => ({ lines, moved: new Set(moved) })

function select(path: string, source: string[], lines: AddedLines): ReturnType<typeof selectLines> {
  return selectLines(new Map([[path, lines]]), () => source.join('\n'))
}

describe('parseDiff on real git output', () => {
  let repo: string
  const git = (...args: string[]): string =>
    execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', ...args], { cwd: repo, encoding: 'utf8' })

  beforeEach(() => {
    repo = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
    git('init', '-q')
  })
  afterEach(() => rmSync(repo, { recursive: true }))

  test('numbers added lines and marks moved ones, across files and new indentation', () => {
    const body = ['pub fn moved_function(a: u32) -> u32 {', '    let doubled = a.wrapping_mul(2);', '    doubled + 1', '}']
    writeFileSync(join(repo, 'a.rs'), ['fn stays() {}', ...body, ''].join('\n'))
    writeFileSync(join(repo, 'b.rs'), 'fn other() {}\n')
    git('add', '.')
    git('commit', '-qm', 'base')
    writeFileSync(join(repo, 'a.rs'), 'fn stays() {}\n')
    writeFileSync(join(repo, 'b.rs'), ['fn other() {}', 'fn brand_new() -> bool { 1 < 2 }', 'mod inner {', ...body.map((l) => `    ${l}`), '}', ''].join('\n'))

    const files = parseDiff(git(...DIFF_ARGS, 'HEAD', '--', '*.rs'))
    expect(files.get('b.rs')!.lines).toEqual([2, 3, 4, 5, 6, 7, 8])
    const { moved } = files.get('b.rs')!
    expect([4, 5, 6, 7].every((n) => moved.has(n))).toBe(true)
    expect([2, 3].some((n) => moved.has(n))).toBe(false)
  })

  test('a renamed file only has its edited lines', () => {
    const lines = Array.from({ length: 30 }, (_, i) => `pub const VALUE_${i}: u32 = ${i};`)
    writeFileSync(join(repo, 'old.rs'), lines.join('\n'))
    git('add', '.')
    git('commit', '-qm', 'base')
    git('mv', 'old.rs', 'new.rs')
    writeFileSync(join(repo, 'new.rs'), lines.with(9, 'pub const VALUE_9: u32 = 900;').join('\n'))

    expect([...parseDiff(git(...DIFF_ARGS, 'HEAD', '--', '*.rs'))]).toEqual([['new.rs', added([10])]])
  })

  // Commits `before`, writes `after` and reads the diff between them.
  function change(before: Record<string, string[]>, after: Record<string, string[]>): ReturnType<typeof parseDiff> {
    const write = (files: Record<string, string[]>): void => {
      for (const [name, lines] of Object.entries(files))
        writeFileSync(join(repo, name), lines.map((l) => `${l}\n`).join(''))
    }
    write(before)
    git('add', '.')
    git('commit', '-qm', 'base')
    write(after)
    git('add', '--intent-to-add', '.')
    return parseDiff(git(...DIFF_ARGS, 'HEAD', '--', '*.rs'))
  }

  test('a short statement or one-line function that moved is moved', () => {
    const files = change({
      'a.rs': ['fn a() {', '    x += 1;', '    keep();', '}', 'fn b() {', '    keep();', '}', 'fn t() -> bool { 1 < 2 }'],
      'b.rs': ['fn c() {}'],
    }, {
      'a.rs': ['fn a() {', '    keep();', '}', 'fn b() {', '    keep();', '    x += 1;', '}'],
      'b.rs': ['fn c() {}', 'fn t() -> bool { 1 < 2 }', 'fn new() -> bool { 1 < 3 }'],
    })
    expect(Object.fromEntries(files)).toEqual({ 'a.rs': added([6], [6]), 'b.rs': added([2, 3], [2]) })
  })

  test('a removed line explains one added copy, in the longest run', () => {
    const body = ['fn m() {', '    x += 1;', '}']
    const files = change({ 'a.rs': ['fn a() {}', ...body], 'b.rs': ['fn c() {', '    y();', '}'] }, { 'a.rs': ['fn a() {}'], 'b.rs': ['fn c() {', '    x += 1;', '    y();', '}', ...body] })
    expect(files.get('b.rs')).toEqual(added([2, 5, 6, 7], [5, 6, 7]))
  })

  test('swapped edits and lines that appear everywhere are not moved', () => {
    const files = change({
      'a.rs': ['fn a() {', '    if a < b {', '}', 'fn b() {', '    if a <= b {', '}'],
      'b.rs': ['fn b() {', '    Ok(())', '}'],
      'c.rs': ['fn c() {}'],
    }, {
      'a.rs': ['fn a() {', '    if a <= b {', '}', 'fn b() {', '    if a < b {', '}'],
      'b.rs': ['fn b() {', '}'],
      'c.rs': ['fn c() {}', 'fn d() {', '    Ok(())', '}'],
    })
    expect(files.get('a.rs')).toEqual(added([2, 5]))
    expect(files.get('c.rs')).toEqual(added([2, 3, 4]))
  })

  test('two edits that swap a longer condition are not moved, whatever the length', () => {
    const [less, atMost] = [['    if available_bytes < requested_bytes {', '        refuse(available_bytes);'], ['    if available_bytes <= requested_bytes {', '        refuse(requested_bytes);']]
    const files = change(
      { 'a.rs': ['fn a() {', ...less, '    }', '}', 'fn b() {', ...atMost, '    }', '}'] },
      { 'a.rs': ['fn a() {', ...atMost, '    }', '}', 'fn b() {', ...less, '    }', '}'] },
    )
    expect(files.get('a.rs')).toEqual(added([2, 3, 7, 8]))
  })

  test('next to an edited line only a longer match is moved, a short one may be the edit itself', () => {
    const short = change({ 'a.rs': ['fn a() {', '    x += 1;', '    keep();', '}'], 'b.rs': ['fn b() {', '    y(1);', '}'] }, { 'a.rs': ['fn a() {', '    keep();', '}'], 'b.rs': ['fn b() {', '    x += 1;', '    y(2);', '}'] })
    expect(short.get('b.rs')).toEqual(added([2, 3]))
    const body = ['    x += 1;', '    x *= 2;', '    x -= 3;']
    const long = change({ 'c.rs': ['fn c() {', ...body, '    keep();', '}'], 'd.rs': ['fn d() {', '    y(1);', '}'] }, { 'c.rs': ['fn c() {', '    keep();', '}'], 'd.rs': ['fn d() {', ...body, '    y(2);', '}'] })
    expect(long.get('d.rs')).toEqual(added([2, 3, 4, 5], [2, 3, 4]))
  })

  test('an edited condition stays although the same line was deleted elsewhere', () => {
    const files = change({
      'a.rs': ['fn fits() -> bool {', '    size < max', '}'],
      'tests.rs': ['fn t() {}', 'fn within() -> bool {', '    size <= max', '}'],
    }, { 'a.rs': ['fn fits() -> bool {', '    size <= max', '}'], 'tests.rs': ['fn t() {}'] })
    expect(files.get('a.rs')).toEqual(added([2]))
  })

  test('a condition that was spread over lines stays although a test lost the same lines', () => {
    const files = change({
      'a.rs': ['fn a() {', '    if size < max { accept(); }', '}'],
      'b.rs': ['fn b() {}', 'fn c() {', '    if size <= max {', '        accept();', '    }', '}'],
    }, { 'a.rs': ['fn a() {', '    if size <= max {', '        accept();', '    }', '}'], 'b.rs': ['fn b() {}'] })
    expect(files.get('a.rs')!.moved).toEqual(new Set())
  })

  test.each(['src/a_test.rs', 'src/tests.rs', 'tests/a.rs', 'src/a.test.ts'])('what %s lost is new in the product', (path) => {
    const lines = (sign: string): string => ['let ok = size <= max;', 'let more = ok || fits;', 'keep(more);'].map((l) => `${sign}${l}\n`).join('')
    const diff = (from: string): string => `diff --git a/${from} b/${from}\n--- a/${from}\n+++ /dev/null\n@@ -1,3 +0,0 @@\n${lines('-')}diff --git a/src/x.rs b/src/x.rs\n--- a/src/x.rs\n+++ b/src/x.rs\n@@ -4,0 +5,3 @@\n${lines('+')}`
    expect(parseDiff(diff(path)).get('src/x.rs')).toEqual(added([5, 6, 7]))
    expect(parseDiff(diff('src/latest.rs')).get('src/x.rs')).toEqual(added([5, 6, 7], [5, 6, 7]))
  })

  test('takes a very long new file and very many equal lines', () => {
    const file = (name: string, sign: string, lines: number): string => `diff --git a/${name} b/${name}\n--- a/${name}\n+++ b/${name}\n@@ -${sign === '-' ? `1,${lines}` : '0,0'} +${sign === '+' ? `1,${lines}` : '0,0'} @@\n${`${sign}repeated();\n`.repeat(lines)}`
    expect(parseDiff(file('a.rs', '+', 300_000)).get('a.rs')!.lines).toHaveLength(300_000)
    const separate = Array.from({ length: 3000 }, (_, n) => `@@ -${3 * n + 1} +${3 * n + 1} @@\n-repeated();\n+other${n}();\n`).join('')
    const other = Array.from({ length: 3000 }, (_, n) => `@@ -${3 * n},0 +${3 * n + 1} @@\n+repeated();\n`).join('')
    const files = parseDiff(`diff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n${separate}diff --git a/c.rs b/c.rs\n--- a/c.rs\n+++ b/c.rs\n${other}`)
    expect(files.get('c.rs')!.lines).toHaveLength(3000)
  })

  test('inside one hunk new indentation is moved, two swapped edits are not', () => {
    const files = change({
      'a.rs': ['fn a() {', '    x(1);', '    keep();', '    y(1);', '    keep();', '}'],
      'b.rs': ['fn b() {', '    p(a < b);', '    old();', '    p(a <= b);', '}'],
    }, {
      'a.rs': ['fn a() {', '    if c {', '        x(1);', '        keep();', '        y(2);', '        keep();', '    }', '}'],
      'b.rs': ['fn b() {', '    if c {', '        p(a <= b);', '        new();', '        p(a < b);', '    }', '}'],
    })
    expect(files.get('a.rs')).toEqual(added([2, 3, 4, 5, 6, 7], [3, 4, 6]))
    expect(files.get('b.rs')).toEqual(added([2, 3, 4, 5, 6]))
  })

  test('code that looks like a header, and a missing last newline, do not shift anything', () => {
    writeFileSync(join(repo, 'a.rs'), 'one\n-- a/x.rs\nlast')
    git('add', '.')
    git('commit', '-qm', 'base')
    writeFileSync(join(repo, 'a.rs'), 'one\n++ b/x.rs\n@@ -1 +1 @@\nend')
    expect([...parseDiff(git(...DIFF_ARGS, 'HEAD', '--', '*.rs'))]).toEqual([['a.rs', added([2, 3, 4])]])
  })

  test('names with a space or quotes keep their own lines', () => {
    mkdirSync(join(repo, 'crates/pool/src'), { recursive: true })
    const [plain, space, quote] = ['a.rs', 'b c.rs', 'd"\\é.rs'].map((n) => `crates/pool/src/${n}`) as [string, string, string]
    const files = change({ [plain]: ['fn a() {}'], [space]: ['fn b() {}'], [quote]: ['fn d() {}'] }, {
      [plain]: ['fn a() {}', 'fn a2() {}'],
      [space]: ['fn b() {}', 'fn b2() {}', 'fn b3() {}'],
      [quote]: ['fn d0() {}', 'fn d() {}'],
    })
    const escaped = 'crates/pool/src/d\\"\\\\é.rs'
    expect([...files]).toEqual([[plain, added([2])], [space, added([2, 3])], [escaped, added([1])]])

    const read = (path: string): string => readFileSync(join(repo, path), 'utf8')
    expect(() => selectLines(files, read)).toThrow(`cannot check a file with this name: ${escaped}`)
    files.delete(escaped)
    const { diff } = selectLines(files, read)
    expect(diff).toContain('+++ b/pool/src/b c.rs\t\n@@ -1,0 +2,2 @@\n+fn b2() {}\n+fn b3() {}\n')
    const inSpace = { name: 'b', file: 'pool/src/b c.rs', span: { start: { line: 3 }, end: { line: 3 } } }
    expect(splitByDiff([inSpace], diff)).toEqual({ inside: [inSpace], reaching: [] })
  })
})

describe('selectLines', () => {
  const source = [
    'fn a() -> bool {',
    '    // why',
    '    1 < 2',
    '}',
    '',
    '#[cfg(test)]',
    'mod tests {',
    '    fn t() {}',
    '}',
    'fn b() {}',
  ]

  test('test modules end at their closing brace', () => {
    expect([...testLines(source)]).toEqual([6, 7, 8, 9])
  })

  test.each([
    ['a test function, with its other attributes', [0, '#[should_panic]', '#[test]', 'fn t() {', '    x();', '}', 0]],
    ['a nested test module', ['mod inner {', 0, '    #[cfg(test)]', '    pub(crate) mod tests {', '        fn t() {}', '    }', 0, '    fn product() {}', '}']],
    ['a one-line item', [0, '#[cfg(all(test, unix))]', 'use a::b;', 0, 'fn product() {}']],
    ['brackets in strings, characters and comments', [0, '#[tokio::test]', 'async fn t() {', '    x("}", r#"', '}', '"#, \'}\', b\'\\\'\'); // }', '}', 0, 'fn product() {}']],
    ['a block comment inside another one', [0, '#[test]', 'fn t() {', '    /* a /* b */ } " */', '    x();', '}', 0, 'fn product() {}']],
    ['test among nested conditions', [0, '#[cfg(all(unix, any(feature = "a", feature = "b"), test))]', 'fn t() {}', '#[cfg(all(unix, all(not(windows), test)))]', 'fn u() {}', 0, 'fn product() {}']],
    ['nested conditions that also hold without test', ['#[cfg(any(all(unix, test), windows))]', 'fn a() {}', '#[cfg(all(unix, any(feature = "a", test)))]', 'fn b() {}', '#[cfg(all(unix, not(all(unix, test))))]', 'fn c() {}']],
    ['product code for some or all builds', ['#[cfg(not(test))]', 'fn a() {}', '#[cfg(any(test, unix))]', 'fn b() {}', '#[cfg(feature = "test")]', 'fn c() {}']],
    ['a field, so the next one stays product', ['struct A {', '    #[cfg(test)]', '    a: u8,', '    b: u8,', '}']],
  ] satisfies [string, (string | 0)[]][])('test lines: %s', (_, marked) => {
    // The lines between two zeros are the test lines.
    const source: string[] = []
    const expected: number[] = []
    let test = false
    for (const line of marked) {
      if (line === 0) {
        test = !test
        continue
      }
      source.push(line)
      if (test)
        expected.push(source.length)
    }
    expect([...testLines(source)]).toEqual(expected)
  })

  test('a change to only a direct test function leaves nothing to check', () => {
    expect(select('crates/pool/src/a.rs', ['#[test]', 'fn t() {', '    x();', '}'], added([1, 2, 3, 4])))
      .toEqual({ diff: '', count: 0, skipped: ['crates/pool/src/a.rs: 4 lines, tests'] })
  })

  test('keeps product lines and names what it skips', () => {
    expect(select('crates/pool/src/a.rs', source, added([2, 3, 8, 10], [10]))).toEqual({
      diff: '--- a/pool/src/a.rs\n+++ b/pool/src/a.rs\n@@ -1,0 +2,2 @@\n+    // why\n+    1 < 2\n',
      count: 1,
      skipped: [
        'crates/pool/src/a.rs: 1 line, tests',
        'crates/pool/src/a.rs: 1 line, comments or blank',
        'crates/pool/src/a.rs: 1 line, moved',
      ],
    })
  })

  test('later hunks count the lines inserted before them', () => {
    expect(select('crates/wire/src/a.rs', source, added([1, 3, 4, 10])).diff.match(/^@@.*$/gm))
      .toEqual(['@@ -0,0 +1,1 @@', '@@ -1,0 +3,2 @@', '@@ -6,0 +10,1 @@'])
  })

  test('a line comment ends only at a line feed', () => {
    expect(select('crates/pool/src/a.rs', ['// note\u2028 /*', 'fn a() -> bool { 1 < 2 }', '// */'], added([2]))).toMatchObject({ count: 1 })
  })

  test('a block comment is a comment, the same text in a string is not', () => {
    const lines = ['/* one', '   two < 3', '*/', 'const A: &str = "/*', '   two < 3', '*/";', 'fn a() {} /* end', '*/']
    const all = lines.map((_, i) => i + 1)
    expect(select('crates/pool/src/a.rs', lines, added(all))).toMatchObject({ count: 4, skipped: ['crates/pool/src/a.rs: 4 lines, comments or blank'] })
    expect(select('crates/pool/src/a.rs', lines, added([1, 2, 3]))).toMatchObject({ count: 0 })
  })

  test('only tests and comments leave nothing to check', () => {
    expect(select('crates/pool/src/a.rs', source, added([2, 5, 8]))).toMatchObject({ diff: '', count: 0 })
  })

  test.each([
    ['crates/types/src/lib.rs', 'in a part this job does not check'],
    ['crates/core/src/engine.rs', 'in a part this job does not check'],
    ['crates/wire/tests/a.rs', 'tests or other code outside the product'],
    ['crates/pool/src/decider/tests.rs', 'tests or other code outside the product'],
  ])('skips %s', (path, reason) => {
    expect(select(path, source, added([1]))).toEqual({ diff: '', count: 0, skipped: [`${path}: 1 line, ${reason}`] })
  })

  test('skips generated files', () => {
    expect(select('crates/wire/src/a.rs', ['// @generated', 'fn a() {}'], added([2])).skipped)
      .toEqual(['crates/wire/src/a.rs: 1 line, generated'])
  })
})

function mutant(name: string, start = 1, end = start): Mutant {
  return { name, file: 'pool/src/a.rs', span: { start: { line: start }, end: { line: end } } }
}

test('a change that reaches past the added lines is not made', () => {
  const { diff } = select('crates/pool/src/a.rs', ['fn a() {', '    x();', '    y();', '}'], added([2, 3]))
  const [body, both, one] = [mutant('body', 1, 4), mutant('both', 2, 3), mutant('one', 3)]
  expect(splitByDiff([body, both, one], diff)).toEqual({ inside: [both, one], reaching: [body] })
})

describe('report', () => {
  const outcome = (name: string, summary: string): Outcome => ({ scenario: { Mutant: mutant(name) }, summary })
  const baseline: Outcome = { scenario: 'Baseline', summary: 'Success' }
  const mutants = ['caught', 'missed', 'broken', 'slow', 'never'].map((n) => mutant(n))
  const outcomes = [baseline, outcome('caught', 'CaughtMutant'), outcome('missed', 'MissedMutant'), outcome('broken', 'Unviable'), outcome('slow', 'Timeout')]

  test('out of time and not run are never counted as noticed', () => {
    const { text, unmeasured, incomplete } = report(mutants, outcomes, true)
    expect(unmeasured).toBeUndefined()
    expect(incomplete).toBe(true)
    expect(report(mutants.slice(0, 4), outcomes, true).incomplete).toBe(false)
    expect(text).toContain([
      '| noticed by a test | 1 |',
      '| not noticed | 1 |',
      '| not run | 1 |',
      '| does not build | 1 |',
      '| out of time | 1 |',
    ].join('\n'))
    expect(text).toContain('**not noticed**\n\n```text\ncrates/missed\n```')
    expect(text).toContain('**not run**\n\n```text\ncrates/never\n```')
    expect(text).toContain('**out of time**\n\n```text\ncrates/slow\n```')
    expect(text).not.toContain('crates/caught')
  })

  test('an unknown result is not run', () => {
    expect(report([mutant('odd'), mutant('caught')], [baseline, outcome('odd', 'Failure'), outcome('caught', 'CaughtMutant')], true).text).toContain('| not run | 1 |')
  })

  test('fails when results and list do not match', () => {
    expect(() => report(mutants, outcomes, false)).toThrow('1 changes have no result')
    expect(() => report([mutant('caught')], outcomes, true)).toThrow('do not match')
  })

  test('fails when the tests are red on the unchanged code, also when stopped, and when they never ran', () => {
    for (const summary of ['Failure', 'Timeout'])
      expect(() => report(mutants, [{ ...baseline, summary }], true)).toThrow('did not pass on the unchanged code')
    expect(() => report(mutants, [], false)).toThrow('did not pass on the unchanged code')
  })

  test('never scores a result when the unchanged code has none, also when stopped', () => {
    expect(() => report(mutants, outcomes.slice(1), true)).toThrow('none for the unchanged code')
  })

  test.each([
    ['during the tests on the unchanged code', [], 'the tests finished on the unchanged code'],
    ['before the first result', [baseline], 'any change had a result'],
  ] satisfies [string, Outcome[], string][])('stopped %s: nothing was measured, every change is not run', (_, none, why) => {
    const { text, unmeasured } = report([mutant('a'), mutant('b')], none, true)
    expect(unmeasured).toBe(`the time was up before ${why}`)
    expect(text).toBe('**not run**\n\n```text\ncrates/a\ncrates/b\n```')
  })
})

// What cargo-mutants 27.1.0 leaves in its output directory `out`.
function writeOut(out: string, { json, log = '\n*** result: Success\n\n*** result: Success\n', lists = {} }: { json: string, log?: string, lists?: Record<string, string> }): void {
  mkdirSync(join(out, 'log'), { recursive: true })
  writeFileSync(join(out, 'outcomes.json'), json)
  writeFileSync(join(out, 'log', 'baseline.log'), log)
  for (const name of ['caught', 'missed', 'unviable', 'timeout'])
    writeFileSync(join(out, `${name}.txt`), lists[name] ?? '')
}

describe('readOutcomes', () => {
  let out: string
  beforeEach(() => {
    out = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
  })
  afterEach(() => rmSync(out, { recursive: true }))
  const baseline: Outcome = { scenario: 'Baseline', summary: 'Success' }
  const listed = (name: string, summary: string): Outcome => ({ scenario: { Mutant: { name } }, summary })
  const json = JSON.stringify({ outcomes: [baseline, { scenario: { Mutant: mutant('a') }, summary: 'CaughtMutant' }], total_mutants: 1 }, null, 2)

  test('takes the lists for a record cut off anywhere by a kill, and only then', () => {
    const lists = { caught: 'a\nb\n', missed: 'c\n', unviable: 'd\n', timeout: 'e\nhalf a na' }
    writeOut(out, { json, lists })
    expect(readOutcomes(out, true)).toEqual({ outcomes: (JSON.parse(json) as { outcomes: Outcome[] }).outcomes, cut: false })
    const outcomes = [baseline, listed('a', 'CaughtMutant'), listed('b', 'CaughtMutant'), listed('c', 'MissedMutant'), listed('d', 'Unviable'), listed('e', 'Timeout')]
    for (let length = 0; length < json.length; length++) {
      writeFileSync(join(out, 'outcomes.json'), json.slice(0, length))
      expect(readOutcomes(out, true)).toEqual({ outcomes, cut: true })
      expect(() => readOutcomes(out, false)).toThrow(SyntaxError)
    }
    writeFileSync(join(out, 'outcomes.json'), 'garbage')
    expect(() => readOutcomes(out, true)).toThrow(SyntaxError)
  })

  test('does not count a result that is in the cut off record but not yet in a list', () => {
    writeOut(out, { json: json.slice(0, -5) })
    expect(readOutcomes(out, true).outcomes).toEqual([baseline])
  })

  test.each([
    ['failed', '\n*** result: Success\n\n*** result: Failure(101)\n'],
    ['ran out of time', '\n*** result: Success\n\n*** result: Timeout\n'],
    ['left no result', '\n*** baseline\n'],
  ])('a cut off record does not hide that the unchanged code %s', (_, log) => {
    writeOut(out, { json: '', log })
    expect(() => report([mutant('a')], readOutcomes(out, true).outcomes, true)).toThrow('did not pass on the unchanged code')
  })
})

describe('run', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  // Does `then` when asked to stop, and hangs until that happens.
  const onStop = (then: string): string => `trap "kill \\$!; ${then}" TERM; sleep 20 & wait`
  // What cargo-mutants 27.1.0 does.
  const log = (...lines: string[]): string => lines.map((l) => `echo '${l}' >&2; `).join('')
  const internal = (error: string): string => `ERROR scenario execution internal error err=${error} phase=Test`
  const interrupted = `${log('ERROR interrupted', internal('interrupted'), 'Error: interrupted')}exit 1`

  // A `cargo` that does `list` when asked for the list, by default giving two changes, and else `then`,
  // by default hanging until it is stopped. `outcomes` is the record it leaves behind. The selection was made `age` minutes ago.
  function runWith({ outcomes, list = `exec cat '${dir}/list.json'`, then = 'exec sleep 20', age = 0, minutes = 0.02 }: { outcomes?: Outcome[], list?: string, then?: string, age?: number, minutes?: number }): { status: number | null, summary: string } {
    writeFileSync(join(dir, 'product.diff'), select('crates/pool/src/a.rs', ['fn a() {}'], added([1])).diff)
    writeFileSync(join(dir, 'selection.json'), JSON.stringify({ started: Date.now() - age * 60_000, text: 'the selection' }))
    writeFileSync(join(dir, 'list.json'), JSON.stringify([mutant('first'), mutant('second')]))
    if (outcomes)
      writeOut(join(dir, 'mutants.out'), { json: JSON.stringify({ outcomes }) })
    writeFileSync(join(dir, 'cargo'), `#!/bin/sh\ncase "$*" in *--list*) touch '${dir}/listed'\n${list}\nexit;; esac\ntouch '${dir}/started'\n${then}\n`, { mode: 0o755 })
    writeFileSync(join(dir, 'summary.md'), '')
    const { status } = spawnSync(process.execPath, [resolve(import.meta.dirname, '../mutation-rust.ts'), 'run', dir, String(minutes)], {
      env: { ...process.env, PATH: `${dir}${delimiter}${process.env['PATH']}`, GITHUB_STEP_SUMMARY: join(dir, 'summary.md') },
    })
    return { status, summary: readFileSync(join(dir, 'summary.md'), 'utf8') }
  }
  const green: Outcome = { scenario: 'Baseline', summary: 'Success' }

  test('time up before the tests finished on the unchanged code: green, and the first line says nothing was measured', () => {
    const { status, summary } = runWith({})
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: incomplete, nothing was measured, because the time was up before the tests finished on the unchanged code\n\nthe selection\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/first\ncrates/second\n```')
    expect(summary).not.toMatch(/noticed|passed/)
  })

  test('time already spent since the selection: green, and cargo never starts', () => {
    const { status, summary } = runWith({ age: 41, minutes: 40 })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: incomplete, nothing was measured, because the time was up before the run could start\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/pool\n```')
    expect(existsSync(join(dir, 'listed'))).toBe(false)
  })

  test.each([
    ['before it handles signals', 'exec sleep 20'],
    ['and says so', onStop(interrupted)],
  ])('time up during the listing, which stops %s: green, names the package, and the tests never start', (_, list) => {
    const { status, summary } = runWith({ list })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: incomplete, nothing was measured, because the time was up before the possible changes were listed\n\nthe selection\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/pool\n```')
    expect(existsSync(join(dir, 'started'))).toBe(false)
  })

  test('a listing that still finishes after the time was up: green, names the changes, and the tests never start', () => {
    const { status, summary } = runWith({ list: onStop(`cat '${dir}/list.json'; exit 0`) })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: incomplete, nothing was measured, because the time was up before the run could start\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/first\ncrates/second\n```')
    expect(existsSync(join(dir, 'started'))).toBe(false)
  })

  test('a run that finishes although it was asked to stop needs every result', () => {
    const complete = [green, ...['first', 'second'].map((n): Outcome => ({ scenario: { Mutant: mutant(n) }, summary: 'CaughtMutant' }))]
    const { status, summary } = runWith({ outcomes: complete, then: onStop('exit 0') })
    expect(status).toBe(0)
    expect(summary).toContain('| noticed by a test | 2 |')
    expect(summary).not.toContain('Stopped when')
    expect(summary).toMatch(/^### Rust: complete, changes no test notices\n/)
  })

  test('nothing to change inside the lines is a complete run', () => {
    expect(runWith({ list: 'exit 0', minutes: 1 }).summary).toMatch(/^### Rust: complete, nothing was measured, because there is nothing to change inside these lines\n/)
  })

  // The kill comes 20 seconds after the request to stop. `exec` keeps the ignored signal and leaves no second process behind.
  const runKilled = (before = ''): ReturnType<typeof runWith> => runWith({ then: `trap "" TERM; ${before}exec sleep 45` })

  test('killed right after it emptied its record: green, with every result from before', { timeout: 60_000 }, () => {
    writeOut(join(dir, 'mutants.out'), { json: '', lists: { missed: 'first\n' } })
    const { status, summary } = runKilled()
    expect(status).toBe(0)
    expect(summary).toContain('killed while it wrote a result')
    expect(summary).toContain('| not noticed | 1 |\n| not run | 1 |')
  })

  test('killed after it logged a failure of its own: red', { timeout: 60_000 }, () => {
    writeOut(join(dir, 'mutants.out'), { json: '', lists: { missed: 'first\n' } })
    const { status, summary } = runKilled(log(internal('No space left on device')))
    expect(status).toBe(1)
    expect(summary).toMatch(/^### Rust: broken, nothing was measured: cargo-mutants failed with signal SIGKILL\n/)
  })

  test('understands colored output', () => {
    const { status } = runWith({ then: onStop(`printf '\\033[31mERROR\\033[0m interrupted\\nError: interrupted\\n' >&2; exit 1`) })
    expect(status).toBe(0)
  })

  test('reports what it has after a green run on the unchanged code', () => {
    const { status, summary } = runWith({ outcomes: [green, { scenario: { Mutant: mutant('first') }, summary: 'MissedMutant' }], then: onStop(interrupted) })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: incomplete, changes no test notices among those tried before the time was up\n\nthe selection\n\nStopped when its time was up\.\n/)
    expect(summary).toContain('| not noticed | 1 |\n| not run | 1 |')
  })

  test.each([
    ['red tests on the unchanged code', { then: 'exit 4', minutes: 1 }, 'the tests fail without any change'],
    ['red tests on the unchanged code just before the time was up', { then: onStop('exit 4') }, 'the tests fail without any change'],
    ['a recorded red run on the unchanged code when stopped', { outcomes: [{ ...green, summary: 'Failure' }], then: onStop(interrupted) }, 'the tests did not pass on the unchanged code'],
    ['a broken tool', { then: 'exit 1', minutes: 1 }, 'cargo-mutants failed with exit code 1'],
    ['a tool that says it was interrupted before the time was up', { then: interrupted, minutes: 1 }, 'cargo-mutants failed with exit code 1'],
    ['a tool that breaks while it is stopped', { then: onStop('echo ERROR interrupted >&2; echo Error: write outcomes.json >&2; exit 1') }, 'cargo-mutants failed with exit code 1'],
    ['a tool with another error after the interruption', { then: onStop(`${log('ERROR interrupted', 'Error: interrupted', 'Error: write outcomes.json')}exit 1`) }, 'cargo-mutants failed with exit code 1'],
    ['a tool in which another worker failed', { then: onStop(`${log('ERROR interrupted', 'ERROR Worker thread failed: write outcomes.json', 'Error: interrupted')}exit 1`) }, 'cargo-mutants failed with exit code 1'],
    ['a tool that logs an internal error of its own, in color', { then: onStop(`printf '\\033[31mERROR\\033[0m scenario execution internal error \\033[3merr\\033[0m=disk full phase=Test\\nError: interrupted\\n' >&2; exit 1`) }, 'cargo-mutants failed with exit code 1'],
    ['a tool that crashes while it is stopped', { then: onStop('exit 70') }, 'cargo-mutants failed with exit code 70'],
    ['a tool killed by something else', { then: onStop('kill -KILL \\$\\$') }, 'cargo-mutants failed with signal SIGKILL'],
    ['a run that finishes without every result although it was asked to stop', { outcomes: [green], then: onStop('exit 0') }, 'the run ended by itself but 2 changes have no result'],
    ['a broken listing', { list: 'exit 1', minutes: 1 }, 'cargo-mutants failed with exit code 1'],
    ['a listing that breaks while it is stopped', { list: onStop('echo Error: Failed to run cargo metadata >&2; exit 1') }, 'cargo-mutants failed with exit code 1'],
  ])('is red after %s', (_, options, why) => {
    const { status, summary } = runWith(options)
    expect(status).toBe(1)
    expect(summary).toMatch(new RegExp(`^### Rust: broken, nothing was measured: ${why}\n`))
  })
})
