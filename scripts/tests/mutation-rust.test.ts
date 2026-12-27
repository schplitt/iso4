import { execFileSync, spawnSync } from 'node:child_process'
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { delimiter, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { AddedLines, Mutant, Outcome } from '../mutation-rust.js'
import { dependents, DIFF_ARGS, GROUPS, messageTexts, parseDiff, readOutcomes, report, selectLines, splitByDiff, testLines } from '../mutation-rust.js'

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

  test.each(['core', 'server', 'sqlite', 'storage'])('the V8 group checks %s and leaves the parts of the other group', (part) => {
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
    ['crates/server/src/database_in_sandbox.rs', 'tests or other code outside the product'],
    ['crates/storage/src/faults.rs', 'tests or other code outside the product'],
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
    expect(summary).toMatch(/^### Rust with V8: complete, nothing was measured, because this PR has no product lines to check\n/)
    expect(summary).toContain('crates/core/src/web.js: 1 line, not Rust\ncrates/pool/src/c.rs: 1 line, in a part this job does not check')
  })

  test('an unknown group is refused', () => {
    expect(selectIn(before, {}, 'all')).toEqual({ status: 1, output: '', summary: '' })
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

  test('changes only to message text have counts and lists of their own, for every result', () => {
    const { text } = report([...mutants, ...mutants.map(({ name }) => mutant(`text ${name}`))], [...outcomes, ...outcomes.slice(1).map((o) => {
      const { Mutant: { name } } = o.scenario as { Mutant: { name: string } }
      return outcome(`text ${name}`, o.summary)
    })], true, (m) => m.name.startsWith('text '))
    const [main, messages] = text.split('##### Changes only to message text')
    const counts = '| noticed by a test | 1 |\n| not noticed | 1 |\n| not run | 1 |\n| does not build | 1 |\n| out of time | 1 |'
    expect(main).toContain(counts)
    expect(main).not.toContain('crates/text')
    expect(messages).toContain(counts)
    for (const [result, name] of [['noticed by a test', 'caught'], ['not noticed', 'missed'], ['not run', 'never'], ['does not build', 'broken'], ['out of time', 'slow']])
      expect(messages).toContain(`**${result}**\n\n\`\`\`text\ncrates/text ${name}\n\`\`\``)
  })

  test('without any result, message text is still listed apart', () => {
    expect(report([mutant('a'), mutant('b')], [baseline], true, (m) => m.name === 'b').text)
      .toMatch(/^\*\*not run\*\*\n\n```text\ncrates\/a\n```\n\n##### Changes only to message text\n[\s\S]*\*\*not run\*\*\n\n```text\ncrates\/b\n```$/)
  })

  test('without message text there is no section for it', () => {
    expect(report(mutants, outcomes, true).text).not.toContain('message text')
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
  function runWith({ outcomes, list = `exec cat '${dir}/list.json'`, then = 'exec sleep 20', age = 0, minutes = 0.02, group = 'light', metadata }: { outcomes?: Outcome[], list?: string, then?: string, age?: number, minutes?: number, group?: keyof typeof GROUPS, metadata?: string }): { status: number | null, summary: string } {
    const part = GROUPS[group].parts[1]!
    const inPart = (name: string): Mutant => ({ ...mutant(name), file: `${part}/src/a.rs` })
    writeFileSync(join(dir, 'product.diff'), select(`crates/${part}/src/a.rs`, ['fn a() {}'], added([1]), GROUPS[group]).diff)
    writeFileSync(join(dir, 'selection.json'), JSON.stringify({ started: Date.now() - age * 60_000, group, text: 'the selection' }))
    writeFileSync(join(dir, 'list.json'), JSON.stringify([inPart('first'), inPart('second')]))
    if (outcomes)
      writeOut(join(dir, GROUPS[group].apart ? `${part}/mutants.out` : 'mutants.out'), { json: JSON.stringify({ outcomes }) })
    writeSource(`${part}/src/a.rs`, 'fn a() {}')
    return start(list, then, minutes, undefined, metadata)
  }
  function writeSource(file: string, text: string): void {
    mkdirSync(join(dir, 'crates', file, '..'), { recursive: true })
    writeFileSync(join(dir, 'crates', file), text)
  }
  // Runs a copy of the script, which takes `dir` for the repository, with that `cargo`.
  function start(list: string, then: string, minutes: number, metadata: object = { packages: [] }, describe = `exec cat '${dir}/metadata.json'`): { status: number | null, summary: string } {
    writeFileSync(join(dir, 'metadata.json'), JSON.stringify(metadata))
    writeFileSync(join(dir, 'cargo'), `#!/bin/sh\ncase "$*" in metadata*) ${describe};; *--list*) touch '${dir}/listed'\n${list}\nexit;; esac\necho "$*" >> '${dir}/started'\n${then}\n`, { mode: 0o755 })
    writeFileSync(join(dir, 'summary.md'), '')
    mkdirSync(join(dir, 'scripts'))
    cpSync(resolve(import.meta.dirname, '../mutation-rust.ts'), join(dir, 'scripts/mutation-rust.ts'))
    const { status } = spawnSync(process.execPath, [join(dir, 'scripts/mutation-rust.ts'), 'run', dir, String(minutes)], {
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

  test.each([
    ['light', '### Rust: complete, changes no test notices', false],
    ['v8', '### Rust with V8: complete, changes no test notices', true],
  ] satisfies [keyof typeof GROUPS, string, boolean][])('the group %s has its own title, packages and build limit', (group, title, limited) => {
    const outcomes = [green, ...['first', 'second'].map((n): Outcome => ({ scenario: { Mutant: mutant(n) }, summary: 'MissedMutant' }))]
    const { status, summary } = runWith({ group, outcomes, then: 'exit 2', minutes: 1 })
    expect(status).toBe(0)
    expect(summary.split('\n')[0]).toBe(title)
    expect(summary).toContain('| not noticed | 2 |')
    const args = readFileSync(join(dir, 'started'), 'utf8')
    expect(args.match(/--package \S+/g)).toEqual([`--package iso4-${GROUPS[group].parts[1]}`])
    expect(args.includes('--build-timeout 120 ')).toBe(limited)
    // A process that outlives a kill must not write into the checkout.
    expect(args).not.toContain('--in-place')
  })

  describe('several parts of the V8 group', () => {
    const uses = (name: string, ...names: string[]): object => ({ name: `iso4-${name}`, dependencies: names.map((n) => ({ name: `iso4-${n}`, path: `/${n}`, kind: null })) })
    const metadata = { packages: [uses('core'), uses('server', 'core', 'sqlite', 'storage'), uses('sqlite', 'storage'), uses('storage'), uses('storage-server', 'sqlite', 'storage')] }
    const text = 'fn why() -> &\'static str {\n    "it is in use"\n}\n\nfn a() {\n    eprintln!("closed: {}", why());\n}\n'
    const change = (part: string, name: string): Mutant => ({ ...mutant(`${part}/src/a.rs:2:5: ${name}`, 2), file: `${part}/src/a.rs` })
    const message = (part: string): Mutant => ({ ...change(part, 'text'), genre: 'FnValue', replacement: '""', span: { start: { line: 2, column: 5 }, end: { line: 2, column: 19 } } })
    // `then` runs once per part, with its output directory in `$out`.
    function runParts(mutants: Mutant[], then: string, minutes = 1): ReturnType<typeof start> {
      const parts = ['sqlite', 'server', 'core']
      const files = new Map(parts.map((p) => [`crates/${p}/src/a.rs`, added([1, 2, 3])]))
      writeFileSync(join(dir, 'product.diff'), selectLines(files, GROUPS.v8.parts, () => text).diff)
      writeFileSync(join(dir, 'selection.json'), JSON.stringify({ started: Date.now(), group: 'v8', text: 'the selection' }))
      writeFileSync(join(dir, 'list.json'), JSON.stringify(mutants))
      for (const part of parts) {
        writeSource(`${part}/src/a.rs`, text)
        const own = mutants.filter((m) => m.file.startsWith(`${part}/`))
        writeOut(join(dir, part, 'mutants.out'), { json: JSON.stringify({ outcomes: [green, ...own.map((m) => ({ scenario: { Mutant: m }, summary: 'MissedMutant' }))] }) })
      }
      return start(`exec cat '${dir}/list.json'`, `out=$(echo "$*" | sed 's/.*--output \\([^ ]*\\).*/\\1/')\n${then}`, minutes, metadata)
    }

    test('core comes first, each part with the tests of the crates that use it, also on the unchanged code', () => {
      const { status, summary } = runParts([change('core', 'x'), message('server'), change('sqlite', 'y')], 'exit 2')
      expect(status).toBe(0)
      const runs = readFileSync(join(dir, 'started'), 'utf8').trim().split('\n')
      expect(runs.map((r) => r.match(/--package[ =]\S+/g))).toEqual([
        ['--package iso4-core', '--package=iso4-server'],
        ['--package iso4-server'],
        ['--package iso4-sqlite', '--package=iso4-server', '--package=iso4-storage-server'],
      ])
      expect(runs.join()).not.toContain('--test-package')
      expect(summary.match(/^#+ .*$/gm)).toEqual(['### Rust with V8: complete, changes no test notices', '#### `crates/core`', '#### `crates/server`', '##### Changes only to message text', '#### `crates/sqlite`'])
      expect(summary).toContain('Tests used: `iso4-core`, `iso4-server`.')
      // Every change is listed once.
      for (const name of ['core/src/a.rs:2:5: x', 'server/src/a.rs:2:5: text', 'sqlite/src/a.rs:2:5: y'])
        expect(summary.split(`crates/${name}\n`)).toHaveLength(2)
    })

    test('a part with nothing to change does not start', () => {
      const { status, summary } = runParts([change('sqlite', 'y')], 'exit 2')
      expect(status).toBe(0)
      expect(summary).toContain('There is nothing to change inside the lines of `crates/core`.')
      expect(readFileSync(join(dir, 'started'), 'utf8').trim().split('\n')).toHaveLength(1)
    })

    test('red tests of a crate that uses the part are broken, keep earlier results, and name what did not start', () => {
      const { status, summary } = runParts([change('core', 'x'), change('server', 'z'), message('sqlite')], 'case "$out" in */server) exit 4;; esac; exit 2')
      expect(status).toBe(1)
      expect(summary).toMatch(/^### Rust with V8: broken: the tests fail without any change\n/)
      expect(summary).toContain('**not noticed**\n\n```text\ncrates/core/src/a.rs:2:5: x\n```')
      expect(summary).toMatch(/#### `crates\/sqlite`\n\nNot run: the run broke before it\n\n##### Changes only to message text\n[\s\S]*crates\/sqlite\/src\/a\.rs:2:5: text\n```\n*$/)
    })

    test('a part whose time is up leaves the next one its share', () => {
      const { status, summary } = runParts([change('core', 'x'), change('sqlite', 'y')], `case "$out" in */core) printf '%s' '${JSON.stringify({ outcomes: [green] })}' > "$out/mutants.out/outcomes.json"; ${onStop(interrupted)};; esac; exit 2`, 0.05)
      expect(status).toBe(0)
      expect(summary).toMatch(/^### Rust with V8: incomplete, changes no test notices among those tried before the time was up\n/)
      expect(summary).toContain('#### `crates/core`\n\nNot run: the time was up before any change had a result\n\nNo change has a result from the tests of `iso4-core`, `iso4-server`.\n\n**not run**\n\n```text\ncrates/core/src/a.rs:2:5: x\n```')
      expect(summary).toContain('**not noticed**\n\n```text\ncrates/sqlite/src/a.rs:2:5: y\n```')
    })

    test('after a kill nothing more starts', { timeout: 90_000 }, () => {
      const { status, summary } = runParts([change('core', 'x'), change('sqlite', 'y')], `trap "" TERM; exec sleep 100`, 0.8)
      expect(status).toBe(0)
      expect(readFileSync(join(dir, 'started'), 'utf8').trim().split('\n')).toHaveLength(1)
      expect(summary).toContain('#### `crates/sqlite`\n\nNot run: the run before it had to be killed\n\n**not run**\n\n```text\ncrates/sqlite/src/a.rs:2:5: y\n```')
    })
  })

  test('time up in the V8 group: green, and the first line says nothing was measured', () => {
    const { status, summary } = runWith({ group: 'v8', outcomes: [green], then: onStop(interrupted) })
    expect(status).toBe(0)
    expect(summary).toMatch(/^### Rust with V8: incomplete, nothing was measured, because the time was up before any change had a result\n/)
  })

  // The second one also leaves a process behind that holds the output open.
  test.each(['exec sleep 20', 'trap "" TERM; sleep 20 & while :; do sleep 0.1; done'])('time up while cargo describes the workspace (%s): green, names the changes, and the tests never start', { timeout: 20_000 }, (metadata) => {
    const before = Date.now()
    const { status, summary } = runWith({ group: 'v8', metadata })
    expect(status).toBe(0)
    expect(Date.now() - before).toBeLessThan(10_000)
    expect(summary).toMatch(/^### Rust with V8: incomplete, nothing was measured, because the time was up before the run could start\n/)
    expect(summary).toContain('**not run**\n\n```text\ncrates/first\ncrates/second\n```')
    expect(existsSync(join(dir, 'started'))).toBe(false)
  })

  test.each([
    ['exit 101', 'cargo metadata failed with exit code 101'],
    ['kill -KILL $$', 'cargo metadata failed with signal SIGKILL'],
    // Ends before the time is up, while the process it leaves behind holds the output open for longer.
    ['sleep 20 & exit 101', 'cargo metadata failed with exit code 101'],
    ['sleep 20 & kill -KILL $$', 'cargo metadata failed with signal SIGKILL'],
  ])('cargo cannot describe the workspace (%s): red', { timeout: 20_000 }, (metadata, why) => {
    const { status, summary } = runWith({ group: 'v8', metadata, minutes: 0.05 })
    expect(status).toBe(1)
    expect(summary).toMatch(new RegExp(`^### Rust with V8: broken, nothing was measured: ${why}\n`))
    expect(existsSync(join(dir, 'started'))).toBe(false)
  })

  test('cargo describes the workspace but leaves a process behind that holds the output open: the tests still run', { timeout: 20_000 }, () => {
    const outcomes = [green, ...['first', 'second'].map((n): Outcome => ({ scenario: { Mutant: mutant(n) }, summary: 'MissedMutant' }))]
    const { status, summary } = runWith({ group: 'v8', outcomes, then: 'exit 2', minutes: 1, metadata: `sleep 20 & exec cat '${dir}/metadata.json'` })
    expect(status).toBe(0)
    expect(summary).toContain('| not noticed | 2 |')
  })

  test('red tests on the unchanged code in the V8 group: red', () => {
    const { status, summary } = runWith({ group: 'v8', then: 'exit 4', minutes: 1 })
    expect(status).toBe(1)
    expect(summary).toMatch(/^### Rust with V8: broken, nothing was measured: the tests fail without any change\n/)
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
