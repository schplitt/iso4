import type { ChildProcess } from 'node:child_process'
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { AddedLines, Change, JobResult, Mutant, Plan } from '../mutation-rust.js'
import { deal, dependents, DIFF_ARGS, endTests, isEnding, joinJobs, messageTexts, parseDiff, PARTS, RUNNER, selectLines, splitByDiff, testLines } from '../mutation-rust.js'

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
    expect(select('crates/core/src/v8/a.rs', source, added([2, 3, 4]))).toEqual({
      diff: '--- a/core/src/v8/a.rs\n+++ b/core/src/v8/a.rs\n@@ -3,0 +4,1 @@\n+    1 < 2\n',
      count: 1,
      skipped: ['crates/core/src/v8/a.rs: 2 lines, tests'],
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
    ['crates/types/src/lib.rs', 'in a part this check leaves out'],
    ['crates/wire/tests/a.rs', 'tests or other code outside the product'],
    ['crates/pool/src/decider/tests.rs', 'tests or other code outside the product'],
    ['crates/core/build.rs', 'tests or other code outside the product'],
    ['crates/core/src/testing.rs', 'tests or other code outside the product'],
    ['crates/core/src/testval.rs', 'tests or other code outside the product'],
    ['crates/core/src/v8/testsupport.rs', 'tests or other code outside the product'],
    ['crates/server/src/database_in_sandbox.rs', 'tests or other code outside the product'],
    ['crates/storage/src/faults.rs', 'tests or other code outside the product'],
    ['crates/server/tests/process.rs', 'tests or other code outside the product'],
    ['crates/core/src/webtypes.js', 'not Rust'],
    ['crates/core/src/oom_handler.cc', 'not Rust'],
  ])('skips %s', (path, reason) => {
    expect(select(path, source, added([1]))).toEqual({ diff: '', count: 0, skipped: [`${path}: 1 line, ${reason}`] })
  })

  test.each(Object.keys(PARTS))('checks %s', (part) => {
    expect(select(`crates/${part}/src/v8/a.rs`, source, added([3, 8]))).toEqual({
      diff: `--- a/${part}/src/v8/a.rs\n+++ b/${part}/src/v8/a.rs\n@@ -2,0 +3,1 @@\n+    1 < 2\n`,
      count: 1,
      skipped: [`crates/${part}/src/v8/a.rs: 1 line, tests`],
    })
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
  function selectIn(before: Record<string, string>, after: Record<string, string>): { status: number | null, output: string, summary: string } {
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
    const { status } = spawnSync(process.execPath, [join(dir, 'scripts/mutation-rust.ts'), 'select', join(dir, 'out'), 'HEAD'], { env: { ...process.env, GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: summary } })
    return { status, output: readFileSync(output, 'utf8'), summary: readFileSync(summary, 'utf8') }
  }
  const before = { 'crates/core/src/a.rs': 'fn a() {}\n', 'crates/core/src/web.js': 'a()\n', 'crates/server/src/b.rs': 'fn b() {}\n', 'crates/pool/src/c.rs': 'fn c() {}\n' }

  test('picks changed product lines and prints no summary yet', () => {
    const { status, output, summary } = selectIn(before, { 'crates/core/src/a.rs': 'fn a() {}\nfn a2() {}\n', 'crates/pool/src/c.rs': 'fn c2() {}\n' })
    expect({ status, output, summary }).toEqual({ status: 0, output: 'product_lines=2\n', summary: '' })
    expect(readFileSync(join(dir, 'out', 'product.diff'), 'utf8').match(/^\+.*$/gm)).toEqual(['+++ b/core/src/a.rs', '+fn a2() {}', '+++ b/pool/src/c.rs', '+fn c2() {}'])
    expect(JSON.parse(readFileSync(join(dir, 'out', 'selection.json'), 'utf8'))).toMatchObject({ text: expect.stringContaining('Product lines to check: 2.') as string })
  })

  test('without product lines it says so first and names what it skipped', () => {
    const { status, output, summary } = selectIn(before, { 'crates/core/src/web.js': 'b()\n', 'crates/pool/src/tests.rs': 'fn c2() {}\n' })
    expect({ status, output }).toEqual({ status: 0, output: 'product_lines=0\n' })
    expect(summary).toMatch(/^### Rust: complete, nothing was measured, because this PR has no product lines to check\n/)
    expect(summary).toContain('crates/core/src/web.js: 1 line, not Rust\n')
  })
})

function mutant(name: string, start = 1, end = start): Mutant {
  return { name, file: 'pool/src/a.rs', genre: 'BinaryOperator', replacement: '<=', span: { start: { line: start, column: 1 }, end: { line: end, column: 2 } } }
}

test('a change that reaches past the added lines is not made', () => {
  const { diff } = select('crates/pool/src/a.rs', ['fn a() {', '    x();', '    y();', '}'], added([2, 3]))
  const [body, both, one] = [mutant('body', 1, 4), mutant('both', 2, 3), mutant('one', 3)]
  expect(splitByDiff([body, both, one], diff)).toEqual({ inside: [both, one], reaching: [body] })
})

const names = (count: number, part = 'pool'): Omit<Change, 'job'>[] => Array.from({ length: count }, (_, i) => ({ name: `${part}/src/a.rs:${i + 1}:1: x`, part, message: false, shard: '0/1' }))

describe('deal', () => {
  test('the order is random, but the same for the same changes in any order', () => {
    const changes = names(200)
    const { changes: dealt } = deal(changes)
    expect(deal([...changes].reverse()).changes).toEqual(dealt)
    // Fixed, so that another seed or way to sort shows up here.
    expect(dealt.slice(0, 5).map((c) => c.name.split(':')[1])).toEqual(['128', '32', '8', '112', '87'])
    expect(dealt.map((c) => c.name).sort()).toEqual(changes.map((c) => c.name).sort())
    // The part that runs first comes from the whole list.
    const first = dealt.slice(0, 60).map((c) => Number(c.name.split(':')[1]))
    for (const from of [0, 50, 100, 150])
      expect(first.filter((n) => n > from && n <= from + 50).length).toBeGreaterThan(7)
  })

  test.each([
    [1, 1],
    [30, 1],
    [31, 2],
    [106, 4],
    [257, 6],
    [5000, 6],
  ])('%i changes in the pool take %i jobs, each with the same number of changes', (count, jobs) => {
    const plan = deal(names(count))
    expect(plan.jobs).toBe(jobs)
    const sizes = Array.from({ length: jobs }, (_, i) => plan.changes.filter((c) => c.job === i + 1).length)
    expect(sizes.reduce((a, b) => a + b)).toBe(count)
    expect(Math.max(...sizes) - Math.min(...sizes)).toBeLessThanOrEqual(1)
  })
})

describe('joinJobs', () => {
  const changes: Change[] = ['caught', 'missed', 'broken', 'slow'].map((name, i) => ({ name: `pool/${name}`, part: 'pool', message: false, shard: '0/1', job: i % 2 + 1 }))
  const plan: Plan = { text: 'the selection', jobs: 2, others: { pool: ['iso4-server'] }, changes }
  const one: JobResult = { results: { 'pool/caught': 'CaughtMutant', 'pool/broken': 'Unviable' }, stopped: false }
  const two: JobResult = { results: { 'pool/missed': 'MissedMutant', 'pool/slow': 'Timeout' }, stopped: false }
  const rows = (...counts: number[]): string => ['noticed by a test', 'not noticed', 'not run', 'does not build', 'out of time', 'out of memory'].map((r, i) => `| ${r} | ${counts[i]} |`).join('\n')

  test('joins complete parts and never counts out of time as noticed', () => {
    const { text, broken } = joinJobs(plan, [one, two])
    expect(broken).toBe(false)
    expect(text).toMatch(/^### Rust: complete, changes no test notices\n\nthe selection\n/)
    expect(text).toContain(rows(1, 1, 0, 1, 1, 0))
    expect(text).toContain('**not noticed**\n\n```text\ncrates/pool/missed\n```')
    expect(text).toContain('**out of time**\n\n```text\ncrates/pool/slow\n```')
    expect(text).not.toContain('crates/pool/caught')
    expect(text).toContain('- `crates/pool`: `iso4-server`')
    expect(text).not.toMatch(/incomplete|message text/i)
  })

  test('lists out of memory apart and never counts it as noticed', () => {
    const { text, broken } = joinJobs(plan, [{ ...one, results: { ...one.results, 'pool/caught': 'OutOfMemory' } }, two])
    expect(broken).toBe(false)
    expect(text).toMatch(/^### Rust: complete, changes no test notices\n\nthe selection\n/)
    expect(text).toContain(rows(0, 1, 0, 1, 1, 1))
    expect(text).toContain('**out of memory**\n\n```text\ncrates/pool/caught\n```')
  })

  test('a part whose time was up: incomplete in the first line, not broken', () => {
    const { text, broken } = joinJobs(plan, [one, { results: { 'pool/missed': 'MissedMutant' }, stopped: true }])
    expect(broken).toBe(false)
    expect(text).toMatch(/^### Rust: incomplete: 3 of 4 tried\n\nIncomplete does not count as passed\..*\n\n- Part 2 of 2: the time was up after 1 of 2 changes\.\n\nthe selection\n/)
    expect(text).toContain(rows(1, 1, 1, 1, 0, 0))
    expect(text).toContain('**not run**\n\n```text\ncrates/pool/slow\n```')
  })

  test('says why when no change had a result', () => {
    const none: JobResult = { results: {}, stopped: true }
    expect(joinJobs(plan, [none, none]).text).toMatch(/^### Rust: incomplete: 0 of 4 tried\n\nIncomplete does not count as passed\. Nothing was measured, because the time was up before any change had a result\.\n\n- Part 1 of 2: the time was up after 0 of 2 changes\.\n- Part 2 of 2: the time was up after 0 of 2 changes\.\n\nthe selection\n/)
    expect(joinJobs(plan, [none, undefined]).text).toMatch(/^### Rust: incomplete: 0 of 4 tried, broken\n\nIncomplete does not count as passed\.\n\n- Part 2 of 2 is missing: /)
  })

  test.each([
    ['is missing', undefined, 2, 'Part 2 of 2 is missing: its first step failed, its job was cancelled or took too long, its machine was lost or the upload failed. Its 2 changes count as not run.'],
    ['broke and keeps what it had', { results: { 'pool/missed': 'MissedMutant' }, stopped: false, broken: 'the tests fail without any change' }, 3, 'Part 2 of 2 broke: the tests fail without any change'],
    ['ended early without a reason', { results: { 'pool/missed': 'MissedMutant' }, stopped: false }, 3, 'Part 2 of 2 broke: it ended by itself but 1 changes have no result'],
    ['has the results of another part', one, 2, 'Part 2 of 2 broke: it has results that do not belong to it'],
    ['has a result nobody knows', { results: { 'pool/missed': 'Failure', 'pool/slow': 'Timeout' }, stopped: false }, 3, 'Part 2 of 2 broke: it has results that do not belong to it'],
  ] satisfies [string, JobResult | undefined, number, string][])('a part that %s is named, red and never complete', (_, second, tried, problem) => {
    const { text, broken } = joinJobs(plan, [one, second])
    expect(broken).toBe(true)
    expect(text.split('\n')[0]).toBe(`### Rust: incomplete: ${tried} of 4 tried, broken`)
    expect(text).toContain(`\n- ${problem}\n`)
  })

  test('a part that broke after its last change is not a clean result either', () => {
    expect(joinJobs(plan, [one, { ...two, broken: 'x' }]).text).toMatch(/^### Rust: broken: Part 2 of 2 broke: x\n/)
  })

  test('changes only to message text have counts and lists of their own, for every result', () => {
    const texts = changes.map((c) => ({ ...c, name: c.name.replace('/', '/text '), message: true }))
    const withTexts = ({ results }: JobResult): JobResult => ({ results: { ...results, ...Object.fromEntries(Object.entries(results).map(([name, r]) => [name.replace('/', '/text '), r])) }, stopped: true })
    const never = { name: 'pool/text never', part: 'pool', message: true, shard: '0/1', job: 1 }
    const { text } = joinJobs({ ...plan, changes: [...changes, ...texts, never] }, [withTexts(one), withTexts(two)])
    const [main, messages] = text.split('##### Changes only to message text')
    expect(main).toContain(rows(1, 1, 0, 1, 1, 0))
    expect(main).not.toContain('crates/pool/text')
    expect(messages).toContain(rows(1, 1, 1, 1, 1, 0))
    for (const [result, name] of [['noticed by a test', 'caught'], ['not noticed', 'missed'], ['not run', 'never'], ['does not build', 'broken'], ['out of time', 'slow']])
      expect(messages).toContain(`**${result}**\n\n\`\`\`text\ncrates/pool/text ${name}\n\`\`\``)
  })
})

describe('messageTexts', () => {
  const helper = 'fn why() -> &\'static str {\n    "it is in use"\n}\n'
  const use = 'fn a() {\n    iso4_core::log!("[iso4-v8] cannot open: {}", why());\n}\n'
  const texts = (source: string, file = 'server/src/a.rs'): string[] => [...messageTexts(file, source)]

  test('finds the text of a function used only in messages, at the place cargo-mutants names', () => {
    expect(texts(helper + use)).toEqual(['2:5-2:19'])
    // Columns count characters, not the two units JavaScript stores this one in.
    expect(texts(`${use}${helper.replace(/\n +/, ' ').replace('it', '😀')}`)).toEqual(['4:28-4:41'])
  })

  test.each([
    ['core has its own path to the log', helper + use.replace('iso4_core', 'crate'), 'core/src/a.rs'],
    ['eprintln', helper + use.replace('iso4_core::log', 'eprintln')],
    ['a match arm, several values and a comma at the end', `${helper}fn a() { match x() { _ => iso4_core::log!("run {}: {} (closed)", id(1, 2), why(),), } }`],
    ['several messages', helper + use + use.replace('fn a', 'fn b')],
    ['comments and strings that name it', `// why()\n${helper}${use}fn c() { d("why()"); }`],
  ])('counts as message text: %s', (_, source, file?: string) => {
    expect(texts(source, file)).toHaveLength(1)
  })

  test.each([
    ['a text another file can use', helper.replace('fn', 'pub fn') + use],
    ['an attribute', `#[cold]\n${helper}${use}`],
    ['a method', `impl A {\n    fn b() {}\n    ${helper}}\n${use}`],
    ['a value the code chooses', helper.replace('"it is in use"', 'if b() { "it is in use" } else { "it is gone" }') + use],
    ['more than the text', helper.replace('"it', 'count(); "it') + use],
    ['a code', helper.replace('in use', 'in use, ERR_BUSY') + use],
    ['a system code', helper.replace('in use', 'gone, ENOENT') + use],
    ['a single word', helper.replace('it is in use', 'busy') + use],
    ['an escape', helper.replace('in use', 'in\\x20use') + use],
    ['no use', helper],
    ['an error that code can read as well', `${helper}${use}fn c() -> Error { Error::new(why()) }`],
    ['a value kept first', `${helper}fn a() { let text = why(); iso4_core::log!("closed: {}", text); }`],
    ['a value that is used further', helper + use.replace('why()', 'why().len()')],
    ['a comparison', `${helper}${use}fn c(s: &str) -> bool { s == why() }`],
    ['a test that names it', `${helper}${use}#[cfg(test)]\nmod tests { fn t() { super::why(); } }`],
    ['next to a character of a code', helper + use.replace('{}', 'ERR_{}')],
    ['before a character of a code', helper + use.replace('{}', '{}_1')],
    ['next to another value', helper + use.replace('{}', '{}{}').replace('why()', 'code(), why()')],
    ['a placeholder with a name', helper + use.replace('{}', '{e} {}')],
    ['a format with an escape', helper + use.replace('cannot', 'cannot\\n')],
    ['another macro', helper + use.replace('iso4_core::log', 'format')],
    ['a log of another crate', helper + use.replace('iso4_core::log', 'other::log')],
    ['a message inside another expression', helper + use.replace('iso4_core::log', 'let x = iso4_core::log')],
    ['a file with files below it', `mod b;\n${helper}${use}`],
    ['a file with macros of its own', `macro_rules! eprintln { () => {} }\n${helper}${use}`],
    ['a file with files below it, with a raw name', `mod r#checks;\n${helper}${use}`],
    ['included code', `include!("b.rs");\n${helper}${use}`],
    ['included code, with spaces', `include !("b.rs");\n${helper}${use}`],
    ['included code under another name', `use std::include as other;\nother!("b.rs");\n${helper}${use}`],
    ['a file with macros of its own, with spaces', `macro_rules ! other { () => { why() } }\n${helper}${use}`],
  ])('stays with the other changes: %s', (_, source) => {
    expect(texts(source)).toEqual([])
  })
})

describe('dependents', () => {
  const dependency = (name: string, kind: 'dev' | 'build' | null = null, path: string | null = `/${name}`): object => ({ name, kind, path })
  const usersOf = (packages: Record<string, object[]>): object =>
    Object.fromEntries(dependents(JSON.stringify({ packages: Object.entries(packages).map(([name, dependencies]) => ({ name, dependencies })) })))

  test('the crates that use a crate, also only in tests, but not itself or one from elsewhere', () => {
    expect(usersOf({
      core: [dependency('core', 'dev'), dependency('libc', null, null)],
      server: [dependency('core'), dependency('core', 'dev'), dependency('storage', 'build')],
      storage: [],
      odd: [dependency('core', null, null)],
    })).toEqual({ core: ['server'], server: [], storage: ['server'], odd: [] })
  })

  test('the crates that use it through others, each once', () => {
    // As on the branch that adds the storage program.
    expect(usersOf({
      'server': [dependency('core'), dependency('sqlite', 'dev'), dependency('storage-link', 'dev'), dependency('storage-server', 'dev')],
      'core': [],
      'sqlite': [dependency('storage'), dependency('storage', 'dev')],
      'storage': [],
      'storage-link': [dependency('storage')],
      'storage-server': [dependency('storage'), dependency('storage-link'), dependency('sqlite', 'dev'), dependency('storage', 'dev')],
    })).toEqual({
      'server': [],
      'core': ['server'],
      'sqlite': ['server', 'storage-server'],
      'storage': ['server', 'sqlite', 'storage-link', 'storage-server'],
      'storage-link': ['server', 'storage-server'],
      'storage-server': ['server'],
    })
  })

  test('what only the tests of a crate in between use does not count, and a cycle through tests ends', () => {
    expect(usersOf({
      top: [dependency('middle')],
      middle: [dependency('helper', 'dev'), dependency('base', 'build')],
      helper: [dependency('middle')],
      base: [dependency('helper', 'dev')],
    })).toEqual({ top: [], middle: ['top', 'helper', 'base'], helper: ['middle', 'base'], base: ['top', 'middle', 'helper'] })
  })
})

describe('how a test program is started', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
    mkdirSync(join(dir, 'groups'))
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  // Plain files stand in for the kernel's.
  const runner = (skip: string): string[] => [...RUNNER.slice(1), join(dir, 'groups'), join(dir, 'ran'), skip, join(dir, 'tests')]
  const groups = (): string[] => !existsSync(join(dir, 'groups')) ? [] : readdirSync(join(dir, 'groups')).filter((name) => name.includes('-')).sort()
  // How the programs ended.
  const end = (): string[] => groups().flatMap((name) => ['passed', 'failed', 'stopped'].filter((e) => existsSync(join(dir, 'groups', name, e))))

  function start(program: string, crate = 'iso4-server', skip = '', env = {}): ReturnType<typeof spawnSync> & { stdout: string } {
    writeFileSync(join(dir, 'tests'), `#!/bin/sh\n${program}\n`, { mode: 0o755 })
    return spawnSync(RUNNER[0]!, [...runner(skip), '--quiet'], { encoding: 'utf8', env: { ...process.env, CARGO_PKG_NAME: crate, ...env } }) as ReturnType<typeof start>
  }
  const ends = (pid: string): boolean => spawnSync('sh', ['-c', `for i in 1 2 3 4 5 6 7 8 9 10; do kill -0 ${pid} 2>/dev/null || exit 0; case "$(ps -o stat= -p ${pid})" in Z*) exit 0;; esac; sleep 0.1; done; exit 1`]).status === 0

  test.each([0, 101])('it asks to end at the first failure and passes on the exit code %i', (code) => {
    const { status, stdout } = start(`echo "$RUSTC_BOOTSTRAP $*"; exit ${code}`)
    expect({ status, stdout }).toEqual({ status: code, stdout: '1 --quiet -Zunstable-options --fail-fast\n' })
  })

  test('it leaves out the tests of the crate it is told to, and only those', () => {
    expect(start('exit 101', 'iso4-pool', 'iso4-pool').status).toBe(0)
    expect(start('exit 101', 'iso4-server', 'iso4-pool').status).toBe(101)
  })

  test.each([0, 101])('the program runs in a capped group of its own, which says how it ended with %i', (code) => {
    const { status, stdout } = start(`cd '${dir}'/groups/unchanged-*; cat memory.max; echo; cat memory.swap.max; echo; cat memory.oom.group; echo; cat cgroup.procs; ls -d passed failed cgroup.kill 2>/dev/null; exit ${code}`)
    expect({ status, stdout }).toEqual({ status: code, stdout: '8589934592\n0\n1\n0\n' })
    expect(end()).toEqual([code === 0 ? 'passed' : 'failed'])
    // The kernel ends what the program left behind.
    expect(readFileSync(join(dir, 'groups', groups()[0]!, 'cgroup.kill'), 'utf8')).toBe('1')
  })

  test('every program has a group of its own, which says whether the change was made', () => {
    start('exit 0')
    start('exit 0')
    writeFileSync(join(dir, 'ran'), '')
    start('exit 0')
    start('exit 101')
    expect(groups().map((name) => name.split('-')[0])).toEqual(['change', 'change', 'unchanged', 'unchanged'])
  })

  test.each([
    ['made', (): void => rmSync(join(dir, 'groups'), { recursive: true })],
    // Only a program that runs `sh` finds it, which leaves something in the way of the file it enters by.
    ['entered', (): void => {
      mkdirSync(join(dir, 'bin'))
      writeFileSync(join(dir, 'bin/sh'), '#!/bin/sh\nmkdir "$3/cgroup.procs"\nexec /bin/sh "$@"\n', { mode: 0o755 })
    }],
  ])('without a group that can be %s the tests do not run, and nothing says how they ended', (_, prepare) => {
    prepare()
    const { status, stdout } = start('echo ran', 'iso4-pool', '', { PATH: `${join(dir, 'bin')}${delimiter}${process.env['PATH']}` })
    expect(stdout).toBe('')
    expect(status).toBeGreaterThan(0)
    expect(end()).toEqual([])
  })

  // Starts a program whose runner stands still from the moment the program asks for it, or goes on by itself.
  function startLoose(program: string): ChildProcess {
    writeFileSync(join(dir, 'tests'), `#!/bin/sh\n${program}\n`, { mode: 0o755 })
    return spawn(RUNNER[0]!, runner(''), { detached: true, stdio: 'ignore', env: { ...process.env, CARGO_PKG_NAME: 'iso4-pool' } })
  }
  const until = (ready: string): void => expect(spawnSync('sh', ['-c', `for i in $(seq 200); do ${ready} && exit 0; sleep 0.05; done; exit 1`]).status).toBe(0)

  test('a stop because the time is up reaches the tests', async () => {
    const runner = startLoose(`trap "" TERM; echo $$ > '${dir}/pid'; while :; do sleep 0.1; done`)
    until(`[ -s '${dir}/pid' ]`)
    // As cargo-mutants does it, to the whole process group.
    process.kill(-runner.pid!, 'SIGTERM')
    expect((await once(runner, 'exit'))[0]).toBe(137)
    expect(ends(readFileSync(join(dir, 'pid'), 'utf8').trim())).toBe(true)
    expect(end()).toEqual(['stopped'])
  })

  test.each([
    // Both are there when the runner looks, in any order.
    ['failed just before the stop', 'exit 101', true, 'failed'],
    ['something outside ended', 'kill -KILL $$', false, undefined],
    ['something outside ended just before the stop', 'kill -KILL $$', true, undefined],
  ])('a program that %s is recorded as that', async (_, how, stop, recorded) => {
    const runner = startLoose(`kill -STOP $PPID; ${how}`)
    until(`case "$(ps -o stat= --ppid ${runner.pid})" in Z*) true;; *) false;; esac`)
    if (stop)
      process.kill(-runner.pid!, 'SIGTERM')
    process.kill(-runner.pid!, 'SIGCONT')
    await once(runner, 'exit')
    expect(end()).toEqual(recorded ? [recorded] : [])
  })

  test.each([
    ['runs', 'S (sleeping)', '0', '0', false],
    ['has ended', 'Z (zombie)', '0', '0', true],
    ['still looks alive but was killed', 'R (running)', '0', '100', true],
    ['has a thread that was killed, and other signals', 'R (running)', '4300', '0', true],
    ['has other signals waiting', 'S (sleeping)', '4000', '10200', false],
  ])('a process that %s', (_, state, own, shared, ending) => {
    expect(isEnding(`Name:\ttests\nState:\t${state}\nSigPnd:\t${own.padStart(16, '0')}\nShdPnd:\t${shared.padStart(16, '0')}\nSigBlk:\t0000000000000100\n`)).toBe(ending)
  })

  test('the end of a call leaves a runner the time to end its tests at a stop', async () => {
    writeFileSync(join(dir, 'groups/cgroup.events'), 'populated 0\n')
    const runner = startLoose(`echo $$ > '${dir}/pid'; exec sleep 30`)
    until(`[ -s '${dir}/pid' ]`)
    process.kill(runner.pid!, 'SIGSTOP')
    process.kill(-runner.pid!, 'SIGTERM')
    setTimeout(() => process.kill(runner.pid!, 'SIGCONT'), 1000)
    const ending = endTests(join(dir, 'groups'))
    expect(existsSync(join(dir, 'groups/cgroup.kill'))).toBe(false)
    await ending
    expect(end()).toEqual(['stopped'])
    expect(existsSync(join(dir, 'groups/cgroup.kill'))).toBe(true)
  })

  test.each(['exit 126', 'exit 127', 'kill -HUP $$', 'kill -USR1 $$', 'kill -KILL $$', 'kill -TERM $$'])('a program that ends with %s is not a failed test', (how) => {
    expect(start(how).status).toBeGreaterThan(125)
    expect(end()).toEqual([])
  })

  test.each(['exit 1', 'exit 10', 'exit 125', 'exit 138', 'kill -ABRT $$', 'kill -SEGV $$', 'kill -ILL $$'])('a program that ends with %s is a failed test', (how) => {
    start(how)
    expect(end()).toEqual(['failed'])
  })

  test('when the runner of the tests dies, nothing says how they ended', () => {
    expect(start('kill -KILL $PPID').signal).toBe('SIGKILL')
    expect(end()).toEqual([])
  })
})

describe('endTests', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
    writeFileSync(join(dir, 'cgroup.events'), 'populated 0\nfrozen 0\n')
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  function program(name: string, files: Record<string, string>): void {
    mkdirSync(join(dir, name))
    Object.entries(files).forEach(([file, text]) => writeFileSync(join(dir, name, file), text))
  }
  const events = (kills: number): string => `low 0\nhigh 0\nmax 9\noom 5\noom_kill ${kills}\noom_group_kill 1\n`
  const killed = (): string => readFileSync(join(dir, 'cgroup.kill'), 'utf8')

  test('ends what is left, and reads how each program ended', async () => {
    program('unchanged-0', { 'memory.events': events(0), 'passed': '' })
    program('change-0', { 'memory.events': events(0), 'failed': '' })
    program('change-1', { 'memory.events': events(3), 'passed': '' })
    expect(await endTests(dir)).toEqual({ ended: true, unchanged: [{ killed: false, end: 'passed' }], change: [{ killed: false, end: 'failed' }, { killed: true }] })
    expect(killed()).toBe('1')
  })

  // A program with an end the numbers of which are missing may have hit the cap.
  test.each<[string, Record<string, string>]>([['no numbers', { passed: '' }], ['an empty file', { 'memory.events': '', 'passed': '' }], ['a file without the kills', { 'memory.events': 'oom_group_kill 1\n', 'passed': '' }], ['nothing from its runner', { 'memory.events': events(0) }]])('with %s it is not known how a program ended', async (_, files) => {
    program('change-0', files)
    expect((await endTests(dir)).change).toEqual([{ killed: false }])
  }, 10_000)

  test('says when something is left, and still what is known', async () => {
    writeFileSync(join(dir, 'cgroup.events'), 'populated 1\n')
    program('change-0', { 'memory.events': events(1) })
    expect(await endTests(dir)).toEqual({ ended: false, unchanged: [], change: [{ killed: true }] })
  }, 10_000)

  test.each(['cgroup.kill', 'cgroup.events', 'change-1/memory.events'])('a kill is not lost when %s cannot be used, and it is not known that nothing is left', async (file) => {
    program('change-0', { 'memory.events': events(1) })
    program('change-1', {})
    rmSync(join(dir, file), { force: true })
    mkdirSync(join(dir, file))
    const { ended, change } = await endTests(dir)
    expect({ ended, change }).toEqual({ ended: false, change: [{ killed: true }, { killed: false }] })
    if (file !== 'cgroup.kill')
      expect(killed()).toBe('1')
  }, 10_000)
})

// Several wait for real seconds, which takes longer on a busy machine.
describe('plan, run and join', { timeout: 20_000 }, () => {
  let dir: string
  let group: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-mutation-test-'))
    mkdirSync(join(dir, 'scripts'))
    // The kill comes one second after the request to stop here, instead of 20.
    const source = readFileSync(resolve(import.meta.dirname, '../mutation-rust.ts'), 'utf8')
    expect(source).toContain(' 20_000')
    writeFileSync(join(dir, 'scripts/mutation-rust.ts'), source.replace(' 20_000', ' 1000'))
    mkdirSync(join(dir, 'crates/target'), { recursive: true })
    writeFileSync(join(dir, 'crates/target/built'), '')
    mkdirSync(join(dir, '.cargo'))
    writeFileSync(join(dir, '.cargo/config.toml'), '')
    mkdirSync(join(dir, 'work'))
    group = join(dir, 'groups')
  })
  afterEach(() => rmSync(dir, { recursive: true }))

  // Does `then` when asked to stop, and hangs until that happens.
  const onStop = (then: string): string => `trap "kill \\$!; ${then}" TERM; sleep 20 & wait`
  // What cargo-mutants 27.1.0 does.
  const log = (...lines: string[]): string => lines.map((l) => `echo '${l}' >&2; `).join('')
  const internal = (error: string): string => `ERROR scenario execution internal error err=${error} phase=Test`
  const interrupted = `${log('ERROR interrupted', internal('interrupted'), 'Error: interrupted')}exit 1`

  // Runs a command of a copy of the script, which takes `dir` for the repository, with that `cargo`.
  function script(cargo: string, ...args: string[]): { status: number | null, summary: string, output: string } {
    writeFileSync(join(dir, 'cargo'), `#!/bin/sh\n${cargo}\n`, { mode: 0o755 })
    writeFileSync(join(dir, 'summary.md'), '')
    writeFileSync(join(dir, 'output'), '')
    const { status } = spawnSync(process.execPath, [join(dir, 'scripts/mutation-rust.ts'), args[0]!, join(dir, 'work'), ...args.slice(1)], {
      env: { ...process.env, PATH: `${dir}${delimiter}${process.env['PATH']}`, GITHUB_STEP_SUMMARY: join(dir, 'summary.md'), GITHUB_OUTPUT: join(dir, 'output'), MEMORY_GROUP: group },
    })
    return { status, summary: readFileSync(join(dir, 'summary.md'), 'utf8'), output: readFileSync(join(dir, 'output'), 'utf8') }
  }

  describe('plan', () => {
    const text = 'fn why() -> &\'static str {\n    "it is in use"\n}\n\nfn a() {\n    eprintln!("closed: {}", why());\n}\n'
    const change = (part: string, name: string, end = 2): Mutant => ({ ...mutant(`${part}/src/a.rs:2:5: ${name}`, 2, end), file: `${part}/src/a.rs` })
    const uses = (name: string, ...others: string[]): object => ({ name: `iso4-${name}`, dependencies: others.map((n) => ({ name: `iso4-${n}`, path: `/${n}`, kind: null })) })
    function planWith(mutants: Mutant[], cargo?: string): ReturnType<typeof script> {
      const parts = ['pool', 'server']
      for (const part of parts) {
        mkdirSync(join(dir, 'crates', part, 'src'), { recursive: true })
        writeFileSync(join(dir, 'crates', part, 'src/a.rs'), text)
      }
      writeFileSync(join(dir, 'work/product.diff'), selectLines(new Map(parts.map((p) => [`crates/${p}/src/a.rs`, added([1, 2, 3])])), () => text).diff)
      writeFileSync(join(dir, 'work/selection.json'), JSON.stringify({ text: 'the selection' }))
      writeFileSync(join(dir, 'list.json'), JSON.stringify(mutants))
      // Without the diff there is one more change in the pool, before those of the PR.
      for (const part of parts)
        writeFileSync(join(dir, `list-${part}.json`), JSON.stringify([...part === 'pool' ? [change('pool', 'old')] : [], ...mutants.filter((m) => m.file.startsWith(part))]))
      writeFileSync(join(dir, 'metadata.json'), JSON.stringify({ packages: [uses('pool'), uses('server', 'pool')] }))
      return script(cargo ?? `echo "$*" >> '${dir}/started'\ncase "$1" in metadata) exec cat '${dir}/metadata.json';; esac\nfor list in '${dir}/list.json' '${dir}'/list-*.json; do case "$* " in *in-diff*) break;; *"iso4-$(basename "$list" .json | cut -d- -f2) "*) break;; esac; done\nexec cat "$list"`, 'plan')
    }

    test('writes every change once, with the crates that use its own, and names what is not made', () => {
      const message: Mutant = { ...change('server', 'text'), genre: 'FnValue', replacement: '""', span: { start: { line: 2, column: 5 }, end: { line: 2, column: 19 } } }
      const { status, summary, output } = planWith([change('pool', 'x'), message, change('pool', 'far', 5)])
      expect({ status, summary, output }).toEqual({ status: 0, summary: '', output: 'jobs=[1]\n' })
      const plan = JSON.parse(readFileSync(join(dir, 'work/plan.json'), 'utf8')) as Plan
      expect(plan.others).toEqual({ pool: ['iso4-server'], server: [] })
      expect(plan.changes.toSorted((a, b) => a.part < b.part ? -1 : 1)).toEqual([
        { name: 'pool/src/a.rs:2:5: x', part: 'pool', message: false, shard: '1/3', job: 1 },
        { name: 'server/src/a.rs:2:5: text', part: 'server', message: true, shard: '0/1', job: 1 },
      ])
      expect(plan.text).toMatch(/^the selection\n\nNot made, [\s\S]*crates\/pool\/src\/a\.rs:2:5: far\n```$/)
      expect(readFileSync(join(dir, 'started'), 'utf8')).toContain('--package iso4-pool --package iso4-server --in-diff')
    })

    test('nothing to change: says so first and starts no job', () => {
      const { status, summary, output } = planWith([change('pool', 'far', 5)])
      expect({ status, output }).toEqual({ status: 0, output: 'jobs=[]\n' })
      expect(summary).toMatch(/^### Rust: complete, nothing was measured, because there is nothing to change inside these lines\n\nthe selection\n/)
    })

    test.each([
      ['the listing', 'exit 1'],
      ['the description of the workspace', `case "$1" in metadata) exit 101;; esac; exec cat "$(dirname "$0")/list.json"`],
    ])('is red after %s fails', (_, cargo) => {
      const { status, summary, output } = planWith([change('pool', 'x')], cargo)
      expect({ status, output }).toEqual({ status: 1, output: '' })
      expect(summary).toMatch(/^### Rust: broken: /)
    })
  })

  const NAMES = ['pool/src/a.rs:1:1: replace < with <= in <T as U>::a', 'pool/src/a.rs:2:1: b', 'pool/src/a.rs:3:1: c']
  // What is left of one test program. By default it ended as the result says.
  interface Fake { kills?: number, end?: string }
  // Runs the first of two jobs. The fake cargo-mutants gives each change the result listed for the tests of its own
  // crate or, with `--cargo-arg=--package`, for those of the others, and does `then` instead for the change `at`.
  // `memory` has the test programs of the unchanged code, and then those with the change that was tried.
  function runWith({ own, others = [], at = -1, then = '', minutes = 1, users = ['iso4-server'], memory = [[{}], [{}]], first = '', capped = 'groups' }: { own: string[], others?: string[], at?: number, then?: string, minutes?: number, users?: string[], memory?: [Fake[], Fake[]], first?: string, capped?: string }): { status: number | null, started: string[][], result: JobResult } {
    group = capped && join(dir, capped)
    rmSync(join(dir, 'groups'), { recursive: true, force: true })
    mkdirSync(join(dir, 'groups'))
    rmSync(join(dir, 'work/crates'), { recursive: true, force: true })
    const changes = NAMES.map((name, i) => ({ name, part: 'pool', message: false, shard: `${i}/9`, job: 1 }))
    writeFileSync(join(dir, 'work/plan.json'), JSON.stringify({ text: '', jobs: 2, others: { pool: users }, changes: [...changes, { ...changes[0]!, name: 'pool/other', job: 2 }] } satisfies Plan))
    writeFileSync(join(dir, 'fake.mjs'), `
      import { appendFileSync, mkdirSync, writeFileSync } from 'node:fs'
      const { names, own, others, at, memory } = ${JSON.stringify({ names: NAMES, own, others, at, memory })}
      const args = process.argv.slice(2)
      appendFileSync('${dir}/started', JSON.stringify([process.cwd(), ...args]) + '\\n')
      const value = (name) => args[args.indexOf(name) + 1]
      const i = Number(value('--shard').split('/')[0])
      if (i === at) process.exit(99)
      const summary = (args.some((a) => a.startsWith('--cargo-arg=--package=')) ? others : own)[i]
      const outcomes = [{ scenario: { Mutant: { name: names[i] } }, summary, phase_results: [] }]
      const programs = (run, list) => list.forEach(({ kills = 0, end }, n) => {
        const program = process.env.MEMORY_GROUP + '/' + run + '-' + n
        mkdirSync(program)
        writeFileSync(program + '/memory.events', 'oom_kill ' + kills)
        const last = run === 'change' && n === list.length - 1
        mkdirSync(program + '/' + (end ?? (!last || summary === 'MissedMutant' ? 'passed' : summary === 'CaughtMutant' ? 'failed' : 'stopped')))
      })
      if (!args.includes('--baseline')) programs('unchanged', memory[0])
      if (summary !== 'Unviable') programs('change', memory[1])
      if (!args.includes('--baseline')) outcomes.unshift({ scenario: 'Baseline', summary: 'Success', phase_results: [{ phase: 'Build', duration: 70 }, { phase: 'Test', duration: 30.2 }] })
      mkdirSync(value('--output') + '/mutants.out')
      writeFileSync(value('--output') + '/mutants.out/outcomes.json', JSON.stringify({ outcomes }))
      process.exit({ MissedMutant: 2, Timeout: 3 }[summary] ?? 0)
    `)
    const { status } = script(`export MEMORY_GROUP="$MEMORY_GROUP/$(ls "$MEMORY_GROUP" | sort -n | tail -1)"; echo 'populated 0' > "$MEMORY_GROUP/cgroup.events"; ${first}'${process.execPath}' '${dir}/fake.mjs' "$@"; code=$?; [ $code = 99 ] || exit $code\n${then}`, 'run', '1', String(Date.now() / 1000 + minutes * 60))
    const started = existsSync(join(dir, 'started')) ? readFileSync(join(dir, 'started'), 'utf8').trim().split('\n').map((l) => JSON.parse(l) as string[]) : []
    return { status, started, result: JSON.parse(readFileSync(join(dir, 'work/job-1.json'), 'utf8')) as JobResult }
  }
  const results = (...summaries: string[]): JobResult['results'] => Object.fromEntries(summaries.map((s, i) => [NAMES[i], s]))

  const UNCHANGED = 'the tests did not pass without any change, or did not end normally'
  const WITHOUT = 'it is not known how the tests ended without any change'
  const unknown = (i: number): string => `it is not known how the tests ended with the change \`crates/${NAMES[i]}\``
  // What the runner leaves of a test program that ended by itself, or that the kernel ended.
  const leave = (program: string, kills: number, end = 'stopped'): string => `mkdir -p "$MEMORY_GROUP/${program}/${end}"; echo 'oom_kill ${kills}' > "$MEMORY_GROUP/${program}/memory.events"; `

  test('the other suites only run for what the own tests do not notice', () => {
    const { status, started, result } = runWith({ own: ['CaughtMutant', 'MissedMutant', 'Unviable'], others: ['', 'CaughtMutant', ''] })
    expect(status).toBe(0)
    expect(result).toEqual({ results: results('CaughtMutant', 'CaughtMutant', 'Unviable'), stopped: false })
    expect(started.map((args) => args.filter((a) => a.startsWith('--cargo-arg=--package=')))).toEqual([[], [], ['--cargo-arg=--package=iso4-server'], []])
    // Only there the tests of the crate itself are left out.
    expect(started.map((args) => args.find((a) => a.includes('.runner='))!.endsWith(',"iso4-pool"]'))).toEqual([false, false, true, false])
    // Every set of suites runs on the unchanged code before its first change, which also gives the limit for the next ones.
    expect(started.map((args) => args.includes('--timeout-multiplier') ? 'measures' : args.slice(args.indexOf('--baseline'), args.indexOf('--baseline') + 4).join(' '))).toEqual(['measures', '--baseline skip --timeout 61', 'measures', '--baseline skip --timeout 61'])
  })

  test('works in a copy without what was built, and never in the checkout', () => {
    const { started } = runWith({ own: ['CaughtMutant', 'CaughtMutant', 'CaughtMutant'] })
    for (const [cwd, ...args] of started) {
      expect(cwd).toBe(join(realpathSync(dir), 'work/crates'))
      expect(args).toContain('--in-place')
    }
    expect(existsSync(join(dir, 'work/crates/target'))).toBe(false)
    expect(existsSync(join(dir, 'work/.cargo/config.toml'))).toBe(true)
  })

  test.each([
    ['MissedMutant', 'MissedMutant', 'MissedMutant'],
    ['MissedMutant', 'Timeout', 'Timeout'],
    ['Timeout', 'MissedMutant', 'Timeout'],
    ['Timeout', 'Timeout', 'Timeout'],
    ['Timeout', 'CaughtMutant', 'CaughtMutant'],
    ['MissedMutant', 'Unviable', 'Unviable'],
  ])('%s and then %s is %s', (first, second, whole) => {
    expect(runWith({ own: [first, 'CaughtMutant', 'CaughtMutant'], others: [second] }).result.results[NAMES[0]!]).toBe(whole)
  })

  test('out of memory is final, no other tests run after it', () => {
    const { started, result } = runWith({ own: ['CaughtMutant', 'MissedMutant', 'Timeout'], memory: [[{}], [{}, { kills: 3 }]] })
    expect(started).toHaveLength(3)
    expect(result).toEqual({ results: results('OutOfMemory', 'OutOfMemory', 'OutOfMemory'), stopped: false })
  })

  test('out of memory in the tests of the others counts too', () => {
    // The fake finds this program of the others there and adds its own.
    const others = `case "$*" in *--cargo-arg=--package=*) ${leave('change-1', 1)}:;; esac; `
    const { result } = runWith({ own: ['MissedMutant', 'CaughtMutant', 'CaughtMutant'], others: ['CaughtMutant'], first: others })
    expect(result.results).toEqual(results('OutOfMemory', 'CaughtMutant', 'CaughtMutant'))
  })

  test('a build out of time needs no tests', () => {
    const { result } = runWith({ own: ['Timeout', 'Timeout', 'Timeout'], users: [], memory: [[{}], []] })
    expect(result).toEqual({ results: results('Timeout', 'Timeout', 'Timeout'), stopped: false })
  })

  test.each<[string, string, Fake[]]>([
    ['noticed without a test that failed', 'CaughtMutant', [{ end: 'passed' }]],
    ['noticed without a known end', 'CaughtMutant', [{}, { end: 'nothing' }]],
    ['noticed without any test program', 'CaughtMutant', []],
    ['not noticed although a test failed', 'MissedMutant', [{ end: 'failed' }]],
    ['not noticed without a known end', 'MissedMutant', [{ end: 'nothing' }]],
    ['not noticed without any test program', 'MissedMutant', []],
    ['out of time without a known end', 'Timeout', [{ end: 'nothing' }]],
  ])('%s: ends the part, red, names the change and keeps the earlier results', (_, second, change) => {
    const { status, started, result } = runWith({ own: ['Unviable', second], memory: [[{}], change] })
    expect({ status, calls: started.length }).toEqual({ status: 1, calls: 2 })
    expect(result).toEqual({ results: results('Unviable'), stopped: false, broken: unknown(1) })
  })

  test.each<[string, Fake[]]>([['no test program', []], ['one without a known end', [{}, { end: 'nothing' }]], ['one that failed', [{ end: 'failed' }]]])('ends the part, red, when the run without any change passes with %s', (_, unchanged) => {
    const { status, started, result } = runWith({ own: ['CaughtMutant'], memory: [unchanged, [{}]] })
    expect({ status, calls: started.length }).toEqual({ status: 1, calls: 1 })
    expect(result).toEqual({ results: {}, stopped: false, broken: WITHOUT })
  })

  test.each([['populated 1', 0], ['populated 1', 1], ['', 0]])('ends the part when something may be left: "%s", %i kills', (events, kills) => {
    const { status, started, result } = runWith({ own: ['CaughtMutant'], memory: [[{}], [{ kills }]], first: `echo '${events}' > "$MEMORY_GROUP/cgroup.events"; ` })
    expect({ status, calls: started.length }).toEqual({ status: 1, calls: 1 })
    expect(result).toEqual({ results: kills > 0 ? results('OutOfMemory') : {}, stopped: false, broken: `it is not known whether everything the tests started has ended, with the change \`crates/${NAMES[0]}\`` })
  })

  test('does nothing without a group to cap the memory in', () => {
    const { status, started, result } = runWith({ own: [], capped: '' })
    expect({ status, started }).toEqual({ status: 1, started: [] })
    expect(result.broken).toBe('the memory of the tests cannot be capped, because MEMORY_GROUP was not set up')
    // Also when the time is up already.
    expect(runWith({ own: [], capped: '', minutes: 0 }).result.broken).toBe(result.broken)
  })

  test('is red and says why when the group cannot be used', () => {
    const { status, result } = runWith({ own: [], capped: 'missing' })
    expect(status).toBe(1)
    expect(result).toMatchObject({ results: {}, broken: expect.stringMatching(/^ENOENT: .*mkdir '.*\/missing\/0'$/) as string })
  })

  test('is red when the kernel ended something of the unchanged code although its tests pass', () => {
    const { status, result } = runWith({ own: ['CaughtMutant'], memory: [[{ kills: 1 }], [{}]] })
    expect(status).toBe(1)
    expect(result).toEqual({ results: {}, stopped: false, broken: 'the tests need more than 8192 MB without any change' })
    // A kill with the change is not lost.
    expect(runWith({ own: ['CaughtMutant'], memory: [[{ kills: 1 }], [{ kills: 1 }]] }).result).toEqual({ ...result, results: results('OutOfMemory') })
  })

  test('without other suites the own tests decide', () => {
    const { started, result } = runWith({ own: ['MissedMutant', 'CaughtMutant', 'CaughtMutant'], users: [] })
    expect(started).toHaveLength(3)
    expect(result.results).toEqual(results('MissedMutant', 'CaughtMutant', 'CaughtMutant'))
  })

  test.each([
    ['before it handles signals', 'exec sleep 20'],
    ['and says so', onStop(interrupted)],
    ['and says so in color', onStop(`printf '\\033[31mERROR\\033[0m interrupted\\nError: interrupted\\n' >&2; exit 1`)],
  ])('time up, which stops cargo-mutants %s: green, the change it was at has no result', (_, then) => {
    const { status, started, result } = runWith({ own: ['CaughtMutant', 'CaughtMutant'], at: 1, then, minutes: 0.06 })
    expect(status).toBe(0)
    expect(result).toEqual({ results: results('CaughtMutant'), stopped: true })
    expect(started).toHaveLength(2)
    expect(readFileSync(join(dir, 'groups/1/cgroup.kill'), 'utf8')).toBe('1')
  })

  test('time up while the other suites run: the change has no result', () => {
    // The own tests of the second change do not notice it. The fake one does `then` for both of its runs, so it answers the first itself.
    const answer = `case "$*" in *--cargo-arg=--package=*) exec sleep 20;; esac; ${leave('change-0', 0, 'passed')}mkdir -p '${dir}/work/out/mutants.out'; printf '%s' '${JSON.stringify({ outcomes: [{ scenario: { Mutant: { name: NAMES[1] } }, summary: 'MissedMutant', phase_results: [{ phase: 'Test', duration: 1 }] }] })}' > '${dir}/work/out/mutants.out/outcomes.json'; exit 2`
    const { status, result } = runWith({ own: ['CaughtMutant'], at: 1, then: answer, minutes: 0.06 })
    expect(status).toBe(0)
    expect(result).toEqual({ results: results('CaughtMutant'), stopped: true })
  })

  test('time up in the run without any change: green', () => {
    const { status, result } = runWith({ own: [], at: 0, then: `${leave('unchanged-0', 0)}exec sleep 20`, minutes: 0.06 })
    expect({ status, result }).toEqual({ status: 0, result: { results: {}, stopped: true } })
  })

  test.each<[string, string, JobResult['results'], string]>([
    ['the kernel ended the tests of the unchanged code', leave('unchanged-0', 1), {}, 'the tests need more than 8192 MB without any change'],
    ['the tests of the unchanged code failed', leave('unchanged-0', 0, 'failed'), {}, UNCHANGED],
    ['the tests of the unchanged code ended in an unknown way', leave('unchanged-0', 0, 'nothing'), {}, WITHOUT],
    ['the tests of the change ended in an unknown way', leave('unchanged-0', 0, 'passed') + leave('change-0', 0, 'nothing'), {}, unknown(0)],
    ['the kernel ended the tests of the change after others in an unknown way', leave('unchanged-0', 0, 'nothing') + leave('change-0', 1), results('OutOfMemory'), WITHOUT],
  ])('time up just after %s: red, and says so', (_, before, had, broken) => {
    const { status, result } = runWith({ own: [], at: 0, then: before + onStop(interrupted), minutes: 0.06 })
    expect({ status, result }).toEqual({ status: 1, result: { results: had, stopped: false, broken } })
  })

  test('time up just after the kernel ended the tests of the change: green, and that is listed', () => {
    const { status, result } = runWith({ own: [], at: 0, then: leave('unchanged-0', 0, 'passed') + leave('change-0', 1) + onStop(interrupted), minutes: 0.06 })
    expect({ status, result }).toEqual({ status: 0, result: { results: results('OutOfMemory'), stopped: true } })
  })

  // `exec` keeps the ignored signal and leaves no second process behind.
  test('killed because it does not stop: green', () => {
    const { status, result } = runWith({ own: ['CaughtMutant'], at: 1, then: 'trap "" TERM; exec sleep 45', minutes: 0.06 })
    expect(status).toBe(0)
    expect(result).toEqual({ results: results('CaughtMutant'), stopped: true })
  })

  test.each([
    ['red tests on the unchanged code', { then: 'exit 4' }, UNCHANGED],
    ['tests that hit the cap on the unchanged code', { then: `${leave('unchanged-0', 1)}exit 4` }, 'the tests need more than 8192 MB without any change'],
    ['red tests on the unchanged code just when the time was up', { then: onStop('exit 4'), minutes: 0.06 }, UNCHANGED],
    ['a broken tool', { then: 'exit 1' }, 'cargo-mutants failed with exit code 1'],
    ['a tool that says it was interrupted before the time was up', { then: interrupted }, 'cargo-mutants failed with exit code 1'],
    ['a tool that breaks while it is stopped', { then: onStop('echo ERROR interrupted >&2; echo Error: write outcomes.json >&2; exit 1'), minutes: 0.06 }, 'cargo-mutants failed with exit code 1'],
    ['a tool with another error after the interruption', { then: onStop(`${log('ERROR interrupted', 'Error: interrupted', 'Error: write outcomes.json')}exit 1`), minutes: 0.06 }, 'cargo-mutants failed with exit code 1'],
    ['a tool in which another worker failed', { then: onStop(`${log('ERROR interrupted', 'ERROR Worker thread failed: write outcomes.json', 'Error: interrupted')}exit 1`), minutes: 0.06 }, 'cargo-mutants failed with exit code 1'],
    ['a tool that logs an internal error of its own, in color', { then: onStop(`printf '\\033[31mERROR\\033[0m scenario execution internal error \\033[3merr\\033[0m=disk full phase=Test\\nError: interrupted\\n' >&2; exit 1`), minutes: 0.06 }, 'cargo-mutants failed with exit code 1'],
    ['a tool that crashes while it is stopped', { then: onStop('exit 70'), minutes: 0.06 }, 'cargo-mutants failed with exit code 70'],
    ['a tool killed by something else', { then: 'kill -KILL $$' }, 'cargo-mutants failed with signal SIGKILL'],
    ['a change without a result', { then: `mkdir '${'DIR'}/work/out/mutants.out'; echo '{"outcomes": []}' > '${'DIR'}/work/out/mutants.out/outcomes.json'; exit 0` }, `cargo-mutants gave no result for ${NAMES[1]}`],
  ])('is red after %s, says why and keeps the earlier results', (_, options, why) => {
    const { status, result } = runWith({ own: ['CaughtMutant'], at: 1, ...options, then: options.then.replaceAll('DIR', dir) })
    expect(status).toBe(1)
    expect(result).toEqual({ results: results('CaughtMutant'), stopped: false, broken: why })
    expect(readFileSync(join(dir, 'groups/1/cgroup.kill'), 'utf8')).toBe('1')
  })

  test('a cap that was hit stays when cargo-mutants breaks right after', () => {
    const { status, result } = runWith({ own: [], at: 0, then: `${leave('unchanged-0', 0, 'passed')}${leave('change-0', 1)}exit 70` })
    expect(status).toBe(1)
    expect(result).toEqual({ results: results('OutOfMemory'), stopped: false, broken: 'cargo-mutants failed with exit code 70' })
  })

  test.each([
    ['both parts', { 1: { results: { a: 'CaughtMutant' }, stopped: false }, 2: { results: { b: 'MissedMutant' }, stopped: false } }, 0, '### Rust: complete, changes no test notices'],
    ['one part', { 1: { results: { a: 'CaughtMutant' }, stopped: false } }, 1, '### Rust: incomplete: 1 of 2 tried, broken'],
    ...['cut off', '{}', 'null', '{"results":{"b":["CaughtMutant"]},"stopped":false}', '{"results":{},"stopped":"false"}', '{"results":[],"stopped":true}', '{"results":true,"stopped":true}'].map((text) => [`an unreadable part ${text}`, { 1: { results: { a: 'CaughtMutant' }, stopped: false }, 2: text }, 1, '### Rust: incomplete: 1 of 2 tried, broken'] as const),
    ['no part', {}, 1, '### Rust: incomplete: 0 of 2 tried, broken'],
  ])('join with %s', (_, files, code, first) => {
    const changes = ['a', 'b'].map((name, i): Change => ({ name, part: 'wire', message: false, shard: '0/1', job: i + 1 }))
    writeFileSync(join(dir, 'work/plan.json'), JSON.stringify({ text: 'the selection', jobs: 2, others: { wire: [] }, changes } satisfies Plan))
    for (const [job, result] of Object.entries(files))
      writeFileSync(join(dir, `work/job-${job}.json`), typeof result === 'string' ? result : JSON.stringify(result))
    const { status, summary } = script('exit 1', 'join')
    expect(status).toBe(code)
    expect(summary.split('\n')[0]).toBe(first)
  })
})
