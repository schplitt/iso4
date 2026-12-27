import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { AddedLines, Mutant, Outcome } from '../mutation-rust.js'
import { DIFF_ARGS, GROUPS, parseDiff, readOutcomes, report, selectLines, splitByDiff, testLines } from '../mutation-rust.js'

const added = (lines: number[], moved: number[] = []): AddedLines => ({ lines, moved: new Set(moved) })

const { parts } = GROUPS.light

function select(path: string, source: string[], lines: AddedLines, group = GROUPS.light): ReturnType<typeof selectLines> {
  return selectLines(new Map([[path, lines]]), group.parts, () => source.join('\n'))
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
    expect(() => selectLines(files, parts, read)).toThrow(`cannot check a file with this name: ${escaped}`)
    files.delete(escaped)
    const { diff } = selectLines(files, parts, read)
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
    ['code for tests and the feature only they turn on', ['struct A;', 0, '#[cfg(any(test, feature = "test-support"))]', 'impl A {', '    fn t() {}', '}', '#[cfg(feature = "test-support")]', 'fn u() {}', 0, '#[cfg(not(any(test, feature = "test-support")))]', 'fn product() {}', '#[cfg(any(test, feature = "test-support", unix))]', 'fn b() {}']],
    ['nested conditions that also hold without test', ['#[cfg(any(all(unix, test), windows))]', 'fn a() {}', '#[cfg(all(unix, any(feature = "a", test)))]', 'fn b() {}', '#[cfg(all(unix, not(all(unix, test))))]', 'fn c() {}']],
    ['product code for some or all builds', ['#[cfg(not(test))]', 'fn a() {}', '#[cfg(any(test, unix))]', 'fn b() {}', '#[cfg(feature = "test")]', 'fn c() {}']],
    ['a field, so the next one stays product', ['struct A {', 0, '    #[cfg(test)]', '    a: u8,', 0, '    b: u8,', '}']],
    ['a condition over several lines, which does not shift the lines after it', [0, '#[cfg(any(', '    test,', '    feature', '        =', '        "test-support",', '))]', 'fn t() {', '    x();', '}', 0, 'fn product() -> bool {', '    1 < 2', '}', 0, '#[test]', 'fn u() {', '    y();', '}', 0, 'fn other() {}']],
    ['a return', ['fn a() -> bool {', 0, '    #[cfg(any(test, feature = "test-support"))]', '    return cfg!(test) || b::C', '        .load(D);', 0, '    #[cfg(not(any(test, feature = "test-support")))]', '    false', '}']],
    ['an expression statement', ['fn a(b: &mut [u8]) -> bool {', '    before();', 0, '    #[cfg(test)]', '    CALLS.set(CALLS.get() + 1);', 0, '    b.len() < 2', '}']],
    ['a block', ['fn a() -> u64 {', 0, '    #[cfg(test)]', '    {', '        let b = c();', '        if b != 0 {', '            return b;', '        }', '    }', 0, '    d() + 1', '}']],
    ['statements that go on after a brace', ['fn a() {', 0, '    #[cfg(test)]', '    if let B { c } = d {', '        e();', '    } else {', '        f();', '    }', '    #[cfg(test)]', '    let g: H<I, J> = K {', '        l: 1,', '    }', '    .m();', 0, '    product();', '}']],
    ['a last expression, but not the brace after it', ['fn a() -> u8 {', 0, '    #[cfg(test)]', '    b(1)', 0, '}', 'fn product() {}']],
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

  test('keeps the product lines next to a statement for tests', () => {
    const source = ['fn a() -> bool {', '    #[cfg(test)]', '    CALLS.set(1);', '    1 < 2', '}']
    expect(select('crates/core/src/v8/a.rs', source, added([2, 3, 4]), GROUPS.v8)).toEqual({
      diff: '--- a/core/src/v8/a.rs\n+++ b/core/src/v8/a.rs\n@@ -3,0 +4,1 @@\n+    1 < 2\n',
      count: 1,
      skipped: ['crates/core/src/v8/a.rs: 2 lines, tests'],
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

  test.each(['core', 'server'])('the V8 group checks %s and leaves the parts of the other group', (part) => {
    const lines = added([3, 8])
    expect(select(`crates/${part}/src/v8/a.rs`, source, lines, GROUPS.v8)).toEqual({
      diff: `--- a/${part}/src/v8/a.rs\n+++ b/${part}/src/v8/a.rs\n@@ -2,0 +3,1 @@\n+    1 < 2\n`,
      count: 1,
      skipped: [`crates/${part}/src/v8/a.rs: 1 line, tests`],
    })
    expect(select('crates/wire/src/a.rs', source, lines, GROUPS.v8)).toEqual({ diff: '', count: 0, skipped: ['crates/wire/src/a.rs: 2 lines, in a part this job does not check'] })
  })

  test.each([
    ['crates/core/build.rs', 'tests or other code outside the product'],
    ['crates/core/src/testing.rs', 'tests or other code outside the product'],
    ['crates/core/src/testval.rs', 'tests or other code outside the product'],
    ['crates/core/src/v8/testsupport.rs', 'tests or other code outside the product'],
    ['crates/server/tests/process.rs', 'tests or other code outside the product'],
    ['crates/core/src/webtypes.js', 'not Rust'],
    ['crates/core/src/oom_handler.cc', 'not Rust'],
  ])('the V8 group skips %s', (path, reason) => {
    expect(select(path, source, added([1]), GROUPS.v8)).toEqual({ diff: '', count: 0, skipped: [`${path}: 1 line, ${reason}`] })
  })

  test('skips generated files', () => {
    expect(select('crates/wire/src/a.rs', ['// @generated', 'fn a() {}'], added([2])).skipped)
      .toEqual(['crates/wire/src/a.rs: 1 line, generated'])
  })
})

describe('the select command', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  // Runs a copy of the script in a repository where `after` was written over `before`.
  function selectIn(before: Record<string, string>, after: Record<string, string>, group: string): { status: number | null, output: string, summary: string } {
    const git = (...args: string[]): string =>
      execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', ...args], { cwd: dir, encoding: 'utf8' })
    const write = (files: Record<string, string>): void => {
      for (const [name, text] of Object.entries(files)) {
        mkdirSync(join(dir, name, '..'), { recursive: true })
        writeFileSync(join(dir, name), text)
      }
    }
    git('init', '-q')
    write({ ...before, 'scripts/mutation-rust.ts': readFileSync(resolve(import.meta.dirname, '../mutation-rust.ts'), 'utf8') })
    git('add', '.')
    git('commit', '-qm', 'base')
    write(after)
    const [output, summary] = [join(dir, 'output'), join(dir, 'summary.md')]
    writeFileSync(output, '')
    writeFileSync(summary, '')
    const { status } = spawnSync(process.execPath, [join(dir, 'scripts/mutation-rust.ts'), 'select', 'HEAD', join(dir, 'out'), group], { env: { ...process.env, GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: summary } })
    return { status, output: readFileSync(output, 'utf8'), summary: readFileSync(summary, 'utf8') }
  }
  const before = { 'crates/core/src/a.rs': 'fn a() {}\n', 'crates/core/src/web.js': 'a()\n', 'crates/server/src/b.rs': 'fn b() {}\n', 'crates/pool/src/c.rs': 'fn c() {}\n' }

  test('the V8 group picks changed lines of core and server for the run', () => {
    const { status, output, summary } = selectIn(before, { 'crates/core/src/a.rs': 'fn a() {}\nfn a2() {}\n', 'crates/server/src/b.rs': 'fn b2() {}\n', 'crates/pool/src/c.rs': 'fn c2() {}\n' }, 'v8')
    expect({ status, output, summary }).toEqual({ status: 0, output: 'product_lines=2\n', summary: '' })
    expect(readFileSync(join(dir, 'out', 'product.diff'), 'utf8').match(/^\+.*$/gm)).toEqual(['+++ b/core/src/a.rs', '+fn a2() {}', '+++ b/server/src/b.rs', '+fn b2() {}'])
    expect(JSON.parse(readFileSync(join(dir, 'out', 'selection.json'), 'utf8'))).toMatchObject({ group: 'v8' })
  })

  test('without product lines the V8 group says so first and names what it skipped', () => {
    const { status, output, summary } = selectIn(before, { 'crates/core/src/web.js': 'b()\n', 'crates/pool/src/c.rs': 'fn c2() {}\n' }, 'v8')
    expect({ status, output }).toEqual({ status: 0, output: 'product_lines=0\n' })
    expect(summary).toMatch(/^### Rust with V8: nothing was measured, because this PR has no product lines to check\n/)
    expect(summary).toContain('crates/core/src/web.js: 1 line, not Rust\ncrates/pool/src/c.rs: 1 line, in a part this job does not check')
  })

  test('an unknown group is refused', () => {
    expect(selectIn(before, {}, 'all')).toEqual({ status: 1, output: '', summary: '' })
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
    const { text, unmeasured } = report(mutants, outcomes, true)
    expect(unmeasured).toBeUndefined()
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
  function runWith({ outcomes, list = `exec cat '${dir}/list.json'`, then = 'exec sleep 20', age = 0, minutes = 0.02, group = 'light' }: { outcomes?: Outcome[], list?: string, then?: string, age?: number, minutes?: number, group?: keyof typeof GROUPS }): { status: number | null, summary: string } {
    const part = GROUPS[group].parts[1]!
    const inPart = (name: string): Mutant => ({ ...mutant(name), file: `${part}/src/a.rs` })
    writeFileSync(join(dir, 'product.diff'), select(`crates/${part}/src/a.rs`, ['fn a() {}'], added([1]), GROUPS[group]).diff)
    writeFileSync(join(dir, 'selection.json'), JSON.stringify({ started: Date.now() - age * 60_000, group, text: 'the selection' }))
    writeFileSync(join(dir, 'list.json'), JSON.stringify([inPart('first'), inPart('second')]))
    if (outcomes)
      writeOut(join(dir, 'mutants.out'), { json: JSON.stringify({ outcomes }) })
    writeFileSync(join(dir, 'cargo'), `#!/bin/sh\ncase "$*" in *--list*) touch '${dir}/listed'\n${list}\nexit;; esac\necho "$*" > '${dir}/started'\n${then}\n`, { mode: 0o755 })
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
    expect(summary).toMatch(/^### Rust: nothing was measured, because the time was up before the tests finished on the unchanged code\n\nthe selection\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/first\ncrates/second\n```')
    expect(summary).not.toMatch(/noticed|passed/)
  })

  test.each([
    ['light', '### Rust changes no test notices', false],
    ['v8', '### Rust with V8 changes no test notices', true],
  ] satisfies [keyof typeof GROUPS, string, boolean][])('the group %s has its own title, packages and build limit', (group, title, limited) => {
    const outcomes = [green, ...['first', 'second'].map((n): Outcome => ({ scenario: { Mutant: mutant(n) }, summary: 'MissedMutant' }))]
    const { status, summary } = runWith({ group, outcomes, then: 'exit 2', minutes: 1 })
    expect(status).toBe(0)
    expect(summary.split('\n')[0]).toBe(title)
    expect(summary).toContain('| not noticed | 2 |')
    const args = readFileSync(join(dir, 'started'), 'utf8')
    expect(args.match(/--package \S+/g)).toEqual([`--package iso4-${GROUPS[group].parts[1]}`])
    expect(args.includes('--build-timeout 120 ')).toBe(limited)
  })

  test('time up in the V8 group: green, and the first line says nothing was measured', () => {
    const { status, summary } = runWith({ group: 'v8', outcomes: [green], then: onStop(interrupted) })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust with V8: nothing was measured, because the time was up before any change had a result\n/)
  })

  test('red tests on the unchanged code in the V8 group: red', () => {
    const { status, summary } = runWith({ group: 'v8', then: 'exit 4', minutes: 1 })
    expect(status).toBe(1)
    expect(summary).toMatch(/^### Rust with V8: broken, nothing was measured: the tests fail without any change\n/)
  })

  test('time already spent since the selection: green, and cargo never starts', () => {
    const { status, summary } = runWith({ age: 41, minutes: 40 })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: nothing was measured, because the time was up before the run could start\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/pool\n```')
    expect(existsSync(join(dir, 'listed'))).toBe(false)
  })

  test.each([
    ['before it handles signals', 'exec sleep 20'],
    ['and says so', onStop(interrupted)],
  ])('time up during the listing, which stops %s: green, names the package, and the tests never start', (_, list) => {
    const { status, summary } = runWith({ list })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: nothing was measured, because the time was up before the possible changes were listed\n\nthe selection\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/pool\n```')
    expect(existsSync(join(dir, 'started'))).toBe(false)
  })

  test('a listing that still finishes after the time was up: green, names the changes, and the tests never start', () => {
    const { status, summary } = runWith({ list: onStop(`cat '${dir}/list.json'; exit 0`) })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust: nothing was measured, because the time was up before the run could start\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/first\ncrates/second\n```')
    expect(existsSync(join(dir, 'started'))).toBe(false)
  })

  test('a run that finishes although it was asked to stop needs every result', () => {
    const complete = [green, ...['first', 'second'].map((n): Outcome => ({ scenario: { Mutant: mutant(n) }, summary: 'CaughtMutant' }))]
    const { status, summary } = runWith({ outcomes: complete, then: onStop('exit 0') })
    expect(status).toBe(0)
    expect(summary).toContain('| noticed by a test | 2 |')
    expect(summary).not.toContain('Stopped when')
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
    expect(summary).toMatch(/^### Rust changes no test notices\n\nthe selection\n\nStopped when its time was up\.\n/)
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
