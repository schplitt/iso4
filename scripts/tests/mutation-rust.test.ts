import { execFileSync, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { AddedLines, Mutant, Outcome } from '../mutation-rust.js'
import { DIFF_ARGS, parseDiff, report, selectLines, splitByDiff, testLines } from '../mutation-rust.js'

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

  test('a short line that moved next to an edited one is moved', () => {
    const files = change({ 'a.rs': ['fn a() {', '    x += 1;', '    keep();', '}'], 'b.rs': ['fn b() {', '    y(1);', '}'] }, { 'a.rs': ['fn a() {', '    keep();', '}'], 'b.rs': ['fn b() {', '    x += 1;', '    y(2);', '}'] })
    expect(files.get('b.rs')).toEqual(added([2, 3], [2]))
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
    const text = report(mutants, outcomes, true)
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
    expect(report([mutant('odd')], [baseline, outcome('odd', 'Failure')], true)).toContain('| not run | 1 |')
  })

  test('fails when results and list do not match', () => {
    expect(() => report(mutants, outcomes, false)).toThrow('1 changes have no result')
    expect(() => report([mutant('caught')], outcomes, true)).toThrow('do not match')
  })

  test.each([[[]], [[{ ...baseline, summary: 'Timeout' }]]])('fails without a green run on the unchanged code', (none) => {
    expect(() => report(mutants, none, true)).toThrow('did not finish on the unchanged code')
  })
})

describe('run, stopped by its time limit', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  // A `cargo` that lists two changes, then writes `outcomes` (if any) and hangs until it is stopped.
  function runWith(outcomes?: Outcome[]): { status: number | null, text: string } {
    writeFileSync(join(dir, 'product.diff'), select('crates/pool/src/a.rs', ['fn a() {}'], added([1])).diff)
    writeFileSync(join(dir, 'list.json'), JSON.stringify([mutant('first'), mutant('second')]))
    if (outcomes) {
      mkdirSync(join(dir, 'mutants.out'))
      writeFileSync(join(dir, 'mutants.out', 'outcomes.json'), JSON.stringify({ outcomes }))
    }
    writeFileSync(join(dir, 'cargo'), `#!/bin/sh\ncase "$*" in *--list*) exec cat '${dir}/list.json';; esac\nexec sleep 20\n`, { mode: 0o755 })
    const { status, stdout, stderr } = spawnSync(process.execPath, [resolve(import.meta.dirname, '../mutation-rust.ts'), 'run', dir, '0.01'], {
      encoding: 'utf8',
      env: { ...process.env, PATH: `${dir}${delimiter}${process.env['PATH']}`, GITHUB_STEP_SUMMARY: '' },
    })
    return { status, text: stdout + stderr }
  }

  test('is broken when the tests never finished on the unchanged code', () => {
    const { status, text } = runWith()
    expect(status).toBe(1)
    expect(text).toContain('did not finish on the unchanged code')
    expect(text).not.toContain('| not run |')
  })

  test('reports what it has after a green run on the unchanged code', () => {
    const { status, text } = runWith([{ scenario: 'Baseline', summary: 'Success' }, { scenario: { Mutant: mutant('first') }, summary: 'MissedMutant' }])
    expect(status).toBe(0)
    expect(text).toContain('| not noticed | 1 |\n| not run | 1 |')
  })
})
