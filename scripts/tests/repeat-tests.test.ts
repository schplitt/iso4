import { execFileSync, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { Failure, First, Part, Result, Selection, Verdict } from '../repeat-tests.js'
import { compare, costOf, deal, describeSelection, hasCpuLimit, judge, limitFor, mayBeKnown, readCpuStat, readCutRustOutput, readCutVitestOutput, readRustOutput, readVitestReport, resultOf, selectTests, testLines, testText, turnsLeft } from '../repeat-tests.js'

describe('selectTests on real git commits', () => {
  let repo: string
  const git = (...args: string[]): string =>
    execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', ...args], { cwd: repo, encoding: 'utf8' })
  // `null` removes a file.
  const commit = (files: Record<string, string | null>): void => {
    for (const [path, text] of Object.entries(files)) {
      mkdirSync(dirname(join(repo, path)), { recursive: true })
      if (text === null)
        rmSync(join(repo, path))
      else
        writeFileSync(join(repo, path), text)
    }
    git('add', '-A')
    git('commit', '-qm', 'change')
  }
  const select = (base = 'main'): Selection => selectTests(repo, base, 'HEAD')

  const RUST = `
pub fn product() -> u32 {
    1
}

#[cfg(test)]
const LIMIT: u32 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn first() {
        assert_eq!(super::product(), 1);
    }

    #[test]
    fn second() {
        let text = r#"
}
"#;
        assert!(!text.is_empty());
    }
}
`
  const tsTest = (body: string): string => `import { test } from 'vitest'\n${body}\n`

  beforeEach(() => {
    repo = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
    git('init', '-q', '-b', 'main')
    commit({
      'packages/one/src/index.ts': 'export const a = 1\n',
      'packages/one/tests/a.test.ts': tsTest('test(\'a\', () => {})'),
      'packages/one/tests/b.test.ts': tsTest('import { help } from \'./deep.js\'\ntest(\'b\', help)'),
      'packages/one/tests/c.test.ts': tsTest('test(\'c\', () => spawn(join(dir, \'child.mjs\')))'),
      'packages/one/tests/deep.ts': 'export { help } from \'./helper.js\'\n',
      'packages/one/tests/helper.ts': 'export const help = () => {}\n',
      'packages/one/tests/child.mjs': 'process.exit()\n',
      'packages/one/tests/unused.ts': 'export {}\n',
      'crates/one/Cargo.toml': '[package]\n',
      'crates/one/src/lib.rs': `pub mod part;\n#[cfg(test)]\nmod support;\n`,
      'crates/one/src/part.rs': RUST,
      'crates/one/src/support.rs': 'pub fn help() {}\n',
      'crates/one/testdata/table.txt': '1\n',
      'crates/one/tests/whole.rs': 'mod common;\n#[test]\nfn whole() {}\n',
      'crates/one/tests/alone.rs': '#[test]\nfn alone() { include_str!("../testdata/table.txt"); }\n',
      'crates/one/tests/common/mod.rs': 'pub fn help() {}\n',
    })
    git('checkout', '-qb', 'pr')
  })
  afterEach(() => rmSync(repo, { recursive: true }))

  test('a new test', () => {
    commit({
      'packages/one/tests/new.test.ts': tsTest('test(\'n\', () => {})'),
      'scripts/tests/tool.test.ts': tsTest('test(\'t\', () => {})'),
      'crates/one/tests/new.rs': '#[test]\nfn new() {}\n',
    })
    expect(select()).toEqual({
      chosen: {
        'crates/one/tests/new.rs': ['crates/one/tests/new.rs'],
        'packages/one/tests/new.test.ts': ['packages/one/tests/new.test.ts'],
        'scripts/tests/tool.test.ts': ['scripts/tests/tool.test.ts'],
      },
      unmatched: [],
      removed: [],
    })
  })

  test('a changed body', () => {
    commit({ 'packages/one/tests/a.test.ts': tsTest('test(\'a\', () => { void 1 })') })
    expect(select().chosen).toEqual({ 'packages/one/tests/a.test.ts': ['packages/one/tests/a.test.ts'] })
  })

  test.each([
    ['a body', RUST.replace('product(), 1', 'product(), 2 - 1')],
    ['a body after a brace inside a string', RUST.replace('!text.is_empty()', 'text.len() > 1')],
    ['a value only tests have', RUST.replace('LIMIT: u32 = 1', 'LIMIT: u32 = 3')],
    ['a removed line of a body', RUST.replace('        assert_eq!(super::product(), 1);\n', '')],
  ])('a test inside src: %s', (_, changed) => {
    commit({ 'crates/one/src/part.rs': changed })
    expect(select().chosen).toEqual({ 'crates/one/src': ['crates/one/src/part.rs'] })
  })

  test('product code alone chooses nothing', () => {
    commit({
      'crates/one/src/part.rs': RUST.replace('    1\n', '    2 - 1\n'),
      'packages/one/src/index.ts': 'export const a = 2\n',
      'README.md': 'text\n',
      'crates/one/tests/README.md': 'text\n',
    })
    expect(select()).toEqual({ chosen: {}, unmatched: [], removed: [] })
  })

  test('a changed helper chooses all files that use it, also through another helper', () => {
    commit({ 'packages/one/tests/d.test.ts': tsTest('import \'./helper\'') })
    git('checkout', '-qb', 'next')
    commit({ 'packages/one/tests/helper.ts': 'export const help = () => { void 1 }\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['packages/one/tests/b.test.ts', 'packages/one/tests/d.test.ts'])
  })

  test.each([
    ['packages/one/tests/child.mjs', 'packages/one/tests/c.test.ts'],
    ['crates/one/tests/common/mod.rs', 'crates/one/tests/whole.rs'],
    ['crates/one/testdata/table.txt', 'crates/one/tests/alone.rs'],
    ['crates/one/src/support.rs', 'crates/one/src'],
  ])('the changed helper %s chooses %s', (helper, target) => {
    commit({ [helper]: 'changed\n' })
    expect(select().chosen).toEqual({ [target]: [helper] })
  })

  test('a changed index file chooses the files that name it and those that name its directory', () => {
    commit({
      'packages/one/tests/fixtures/index.ts': 'export const a = 1\n',
      'packages/one/tests/fixtures/more.ts': 'export { a } from \'./index.js\'\n',
      'packages/one/tests/bare.test.ts': tsTest('import \'./fixtures\''),
      'packages/one/tests/named.test.ts': tsTest('import \'./fixtures/index\''),
      'packages/one/tests/whole.test.ts': tsTest('import \'./fixtures/index.js\''),
      'packages/one/tests/through.test.ts': tsTest('import \'./fixtures/more.js\''),
      'packages/one/tests/product.test.ts': tsTest('import \'../src/index.js\''),
    })
    git('checkout', '-qb', 'next')
    commit({ 'packages/one/tests/fixtures/index.ts': 'export const a = 2\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['bare', 'named', 'through', 'whole'].map((name) => `packages/one/tests/${name}.test.ts`))
  })

  test('a helper with brackets in its name chooses the file that uses it', () => {
    commit({ 'packages/one/tests/case(.ts': 'export {}\n', 'packages/one/tests/e.test.ts': tsTest('import \'./case(.js\'') })
    git('checkout', '-qb', 'next')
    commit({ 'packages/one/tests/case(.ts': 'export const a = 1\n' })
    expect(Object.keys(select('pr').chosen)).toEqual(['packages/one/tests/e.test.ts'])
  })

  test('a file whose name is put together at run time chooses what names its directory', () => {
    commit({ 'crates/one/testdata/other.sh': 'exit 1\n' })
    expect(select().chosen).toEqual({ 'crates/one/tests/alone.rs': ['crates/one/testdata/other.sh'] })
  })

  test('code behind test-support chooses the tests of all crates that turn it on', () => {
    commit({
      'crates/one/Cargo.toml': '[features]\ntest-support = []\n',
      'crates/two/Cargo.toml': 'one = { features = ["test-support"] }\n',
      'crates/two/src/main.rs': 'fn main() {}\n',
      'crates/two/tests/two.rs': '#[test]\nfn two() {}\n',
      'crates/three/Cargo.toml': '[package]\n',
      'crates/three/src/lib.rs': '\n',
      'crates/one/src/lib.rs': '#[cfg(any(test, feature = "test-support"))]\npub mod testing;\n',
      'crates/one/src/testing.rs': '#[path = "values.rs"]\npub mod renamed;\n',
      'crates/one/src/values.rs': 'pub fn value() {}\n',
    })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/src/values.rs': 'pub fn value() -> u32 { 1 }\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['crates/one/src', 'crates/one/tests/alone.rs', 'crates/one/tests/whole.rs', 'crates/two/src', 'crates/two/tests/two.rs'])
  })

  test.each([
    ['below an inline module', '#[cfg(test)]\nmod specs {\n    mod inner;\n}\n', 'specs/inner.rs'],
    ['with a path of its own', '#[cfg(test)]\n#[path = "suite.rs"]\nmod renamed;\n', 'suite.rs'],
    ['with a bracket in its file name', '#[cfg(test)]\n#[path = "case(.rs"]\nmod renamed;\n', 'case(.rs'],
    ['below an inline module, beside a product module of the same name', 'mod inner;\n#[cfg(test)]\nmod specs {\n    mod inner;\n}\n', 'specs/inner.rs'],
    ['with a path of its own, beside a product module with that file name', '#[path = "other/suite.rs"]\nmod product;\n#[cfg(test)]\n#[path = "suite.rs"]\nmod renamed;\n', 'suite.rs'],
  ])('a test-only module %s chooses the tests inside src', (_, lib, file) => {
    commit({ 'crates/one/src/lib.rs': lib, [`crates/one/src/${file}`]: 'fn help() {}\n' })
    git('checkout', '-qb', 'next')
    commit({ [`crates/one/src/${file}`]: 'fn help() -> u32 { 1 }\n' })
    expect(select('pr').chosen).toEqual({ 'crates/one/src': [`crates/one/src/${file}`] })
  })

  test('a helper directly in tests chooses its users, and itself only with a test of its own', () => {
    commit({ 'crates/one/tests/flat.rs': 'pub fn help() {}\n', 'crates/one/tests/user.rs': 'mod flat;\n#[test]\nfn user() {}\n', 'crates/one/tests/other.rs': '#[path = "flat.rs"]\nmod renamed;\n#[test]\nfn other() {}\n' })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/tests/flat.rs': 'pub fn help() -> u32 { 1 }\n' })
    expect(Object.keys(select('pr').chosen)).toEqual(['crates/one/tests/other.rs', 'crates/one/tests/user.rs'])
    commit({ 'crates/one/tests/flat.rs': '#[test]\nfn own() {}\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['crates/one/tests/flat.rs', 'crates/one/tests/other.rs', 'crates/one/tests/user.rs'])
  })

  test('a file that lost one of two tests outside a test module is repeated', () => {
    const [first, second] = ['#[test]\nfn first() {\n    a();\n}\n', '#[test]\nfn second() {\n    b();\n}\n']
    commit({ 'crates/one/src/part.rs': `fn product() {}\n\n${first}\n${second}` })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/src/part.rs': `fn product() {}\n\n${second}` })
    expect(select('pr')).toEqual({ chosen: { 'crates/one/src': ['crates/one/src/part.rs'] }, unmatched: [], removed: [] })
  })

  test('a deleted test leaves nothing to repeat, but a file that lost one is repeated', () => {
    commit({
      'packages/one/tests/a.test.ts': null,
      'crates/one/tests/alone.rs': null,
      'crates/one/src/part.rs': RUST.slice(0, RUST.indexOf('#[cfg(test)]\nmod tests')),
    })
    expect(select()).toEqual({
      chosen: {},
      unmatched: [],
      removed: ['crates/one/src/part.rs: tests inside it', 'crates/one/tests/alone.rs', 'packages/one/tests/a.test.ts'],
    })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/tests/whole.rs': 'mod common;\n' })
    expect(select('pr').chosen).toEqual({ 'crates/one/tests/whole.rs': ['crates/one/tests/whole.rs'] })
  })

  test('a renamed file is chosen under its new name', () => {
    git('mv', 'packages/one/tests/a.test.ts', 'packages/one/tests/z.test.ts')
    git('mv', 'crates/one/src/part.rs', 'crates/one/src/piece.rs')
    commit({ 'crates/one/src/lib.rs': 'pub mod piece;\n#[cfg(test)]\nmod support;\n' })
    expect(select()).toEqual({
      chosen: { 'crates/one/src': ['crates/one/src/piece.rs'], 'packages/one/tests/z.test.ts': ['packages/one/tests/z.test.ts'] },
      unmatched: [],
      removed: [],
    })
  })

  test('in a stack only the own change counts, also when the base moved on', () => {
    commit({ 'packages/one/tests/a.test.ts': tsTest('test(\'a\', () => { void 1 })') })
    git('checkout', '-qb', 'upper')
    commit({ 'packages/one/tests/c.test.ts': tsTest('test(\'c\', () => { void 1 })') })
    git('checkout', '-q', 'pr')
    commit({ 'packages/one/tests/b.test.ts': tsTest('test(\'b\', () => { void 1 })') })
    git('checkout', '-q', 'upper')
    expect(Object.keys(select('pr').chosen)).toEqual(['packages/one/tests/c.test.ts'])
  })

  test('a changed test file that leads to no test is named', () => {
    commit({ 'packages/one/tests/unused.ts': 'export const a = 1\n' })
    const selection = select()
    expect(selection).toEqual({ chosen: {}, unmatched: ['packages/one/tests/unused.ts'], removed: [] })
    expect(describeSelection(selection)).toContain('Changed, but no test found that uses it:\n\n```text\npackages/one/tests/unused.ts\n```')
  })
})

describe('testLines', () => {
  const kinds = (attribute: string, item = 'fn a() {}'): unknown[] => [...testLines(`${attribute}\n${item}\nfn product() {}`)]
  test.each([
    ['#[test]', 'test'],
    ['#[tokio::test(flavor = "multi_thread")]', 'test'],
    ['#[cfg(test)]', 'test'],
    ['#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]', 'test'],
    ['#[cfg(all(test, not(miri)))]', 'test'],
    ['#[cfg(any(test, feature = "test-support"))]', 'support'],
  ])('%s only exists in tests', (attribute, kind) => {
    expect(kinds(attribute)).toEqual([[1, kind], [2, kind]])
  })
  test.each(['#[cfg(not(test))]', '#[cfg(not(any(test, feature = "test-support")))]', '#[cfg(any(test, target_os = "linux"))]', '#[cfg(unix)]', '#[cfg_attr(test, inline)]', '#[derive(Debug)]'])('%s is product code', (attribute) => {
    expect(kinds(attribute)).toEqual([])
  })
  test('an item with generics, a field and a statement end where they end', () => {
    expect(kinds('#[cfg(test)]', 'fn a<T, U>(\n) {\n}')).toHaveLength(4)
    expect(kinds('#[cfg(test)]', 'field: u32,')).toHaveLength(2)
    expect(kinds('#[cfg(test)]', 'let a: Map<u32, u32> =\n    b;')).toHaveLength(3)
  })
})

describe('results', () => {
  test('reads the last summary of a Rust test program', () => {
    const inner = 'test result: ok. 9 passed; 0 failed; 0 ignored;'
    expect(readRustOutput(`test a ... FAILED\n\nfailures:\n\n---- a stdout ----\n${inner}\n    indented\n\n\nfailures:\n    m::a\n    m::b\n\ntest result: FAILED. 3 passed; 2 failed; 1 ignored; 0 measured\n`, 'u'))
      .toEqual({ tests: 5, failed: ['u > m::a', 'u > m::b'], empty: [], failures: {} })
    expect(readRustOutput('running 1 test\n', 'u')).toEqual({ tests: 0, failed: [], empty: [] })
    expect(readRustOutput('test a ... FAILED\n', 'u').failed).toEqual(['u > a'])
    expect(readRustOutput('test result: ok. 0 passed; 0 failed; 1 ignored;', 'u').empty).toEqual(['u'])
  })

  test('reads why a Rust test failed, without line numbers', () => {
    const output = `
failures:

---- m::a stdout ----
a log

thread '<unnamed>' (31) panicked at crates/a/src/b.rs:9:4:
inner

and more

thread 'm::a' (30) panicked at crates/a/src/a.rs:1:34:
assertion \`left == right\` failed: why
  left: 1
 right: 2
note: run with \`RUST_BACKTRACE=1\` environment variable to display a backtrace

---- m::b stdout ----
Error: "bad"

and more

---- m::c stdout ----
note: test did not panic as expected at crates/a/src/a.rs:5:1

failures:
    m::a
    m::b
    m::c

test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured
`
    const { failed, failures } = readRustOutput(output, 'crates/a/src (lib)', 'crates/a/src')
    expect(failed).toHaveLength(3)
    // Nothing about `c`, so it can never count as known.
    expect(failures).toEqual({
      'crates/a/src (lib) > m::a': { target: 'crates/a/src', test: 'm::a', message: 'crates/a/src/b.rs:\ninner\n\nand more\ncrates/a/src/a.rs:\nassertion `left == right` failed: why\n  left: 1\n right: 2' },
      'crates/a/src (lib) > m::b': { target: 'crates/a/src', test: 'm::b', message: 'Error: "bad"\n\nand more' },
    })
  })

  test('reads why a Vitest test failed, without line numbers', () => {
    const assertion = { status: 'failed', ancestorTitles: ['y'], title: 'z', failureMessages: ['Error: \u001B[31mno\u001B[39m /r/x\nsecond line\n  at 10:20:30\n    at /r x 10:20:30\n    at /r/a.test.ts:3:4\n    at /r/a b.test.ts:3:4\n    at h (/r/a b.js:3:4)\n    at new Promise (<anonymous>)\n    at f (file:///r/b.js:1:2)\n    at g (node:internal/x:5:6)'], location: { line: 3, column: 2 } }
    const json = JSON.stringify({ testResults: [{ name: '/r/a.test.ts', status: 'failed', message: '', assertionResults: [assertion, { ...assertion, title: 'w', location: null }, { ...assertion, title: 'twice' }, { ...assertion, title: 'twice', status: 'passed' }] }] })
    // Nothing about one without a place or with a double name, so they can never count as known.
    expect(readVitestReport(json, '/r', []).failures).toEqual({ 'a.test.ts > y > z': { target: 'a.test.ts', test: 'y z', line: 3, column: 2, message: 'Error: no x\nsecond line\n  at 10:20:30\n    at /r x 10:20:30\n    at a.test.ts\n    at a b.test.ts\n    at h (a b.js)\n    at new Promise (<anonymous>)\n    at f (file://b.js)\n    at g (node:internal/x)' } })
  })

  test('an error of a whole file counts beside its failed tests', () => {
    const json = JSON.stringify({ testResults: [{ name: '/r/a.test.ts', status: 'failed', message: 'late', assertionResults: [{ status: 'failed', ancestorTitles: [], title: 'z' }] }] })
    expect(readVitestReport(json, '/r', []).failed).toEqual(['a.test.ts > z', 'a.test.ts: the file itself'])
  })

  test('sees every kind of failure in what the real Vitest leaves behind', () => {
    const root = resolve(import.meta.dirname, '../..')
    const dir = mkdtempSync(join(root, 'scripts/tests/repeat-test-'))
    try {
      const file = join(dir, 'a.test.ts').slice(root.length + 1)
      const run = (body: string): Result => {
        writeFileSync(join(root, file), `import { afterAll, describe, expect, test } from 'vitest'\n${body}`)
        const { status, stdout, stderr } = spawnSync(process.execPath, [join(root, 'node_modules/vitest/vitest.mjs'), 'run', file, '--reporter=verbose', '--reporter=json', '--includeTaskLocation', `--outputFile.json=${dir}/out.json`], { cwd: root, encoding: 'utf8' })
        const output = stdout + stderr
        return resultOf(file, 1, { code: status, seconds: 1, cut: false, hung: false }, output, readVitestReport(readFileSync(join(dir, 'out.json'), 'utf8'), root, [file], output))
      }
      const old = 'test(\'old\', () => { expect(1).toBe(2) })\n'
      const failure = `${file} > old`
      const plain = run(old)
      expect(plain).toMatchObject({ tests: 1, failed: [failure], failures: { [failure]: { test: 'old', line: 2, column: 1, message: expect.stringMatching(/^AssertionError: expected 1 to be 2 \/\/ Object\.is equality\n {4}at scripts\/tests\/.*a\.test\.ts\n/) } } })
      expect(testText(plain.failures![failure]!, root, root)).toBe(old.trim())
      expect(run(`${old}describe('d', () => {\n  afterAll(() => { throw new Error('late') })\n  test('ok', () => {})\n})`).failed).toEqual([failure, `${file}: an error in a suite, outside of its tests`])
      expect(run(`${old}afterAll(() => { throw new Error('late') })`).failed).toEqual([failure, `${file}: the file itself`])
      expect(run(`${old}test('ok', () => { void Promise.reject(new Error('loose')) })`).failed).toEqual([failure, `${file}: an error outside of its tests`])
      expect(run('')).toMatchObject({ tests: 0, failed: [], empty: [file] })
    } finally {
      rmSync(dir, { recursive: true })
    }
  }, 60_000)

  test('what a process did, by how it ended', () => {
    const done = { code: 0, seconds: 90, cut: false, hung: false }
    const failed = (ended: Partial<typeof done>, outcome: object = {}, output = '', running: string[] = []): string[] => resultOf('u', 3, { ...done, ...ended }, output, { tests: 2, failed: [], empty: [], ...outcome }, running).failed
    expect(failed({})).toEqual([])
    expect(failed({ code: 139 })).toEqual(['u: ended with signal 11'])
    expect(failed({ code: 1 })).toEqual(['u: ended with exit code 1'])
    expect(failed({ code: 1 }, { failed: ['t'] })).toEqual(['t'])
    expect(failed({ code: 1 }, { tests: 0, empty: ['a'] })).toEqual([])
    // Vitest prints these and leaves them out of its report.
    const unhandled = '\u001B[31m⎯⎯⎯⎯⎯⎯ Unhandled Errors ⎯⎯⎯⎯⎯⎯\u001B[39m\n'
    expect(failed({ code: 1 }, { empty: ['a'] }, unhandled)).toEqual(['u: an error outside of its tests'])
    expect(failed({ code: 1 }, { failed: ['t'] }, unhandled)).toEqual(['t', 'u: an error outside of its tests'])
    // A test that ran for long is a failure when its program had to be stopped, not when the job's time was up.
    expect(failed({ hung: true }, { failed: ['t'] }, '', ['u > a'])).toEqual(['t', 'u > a: stopped after 1.5 minutes'])
    expect(failed({ hung: true })).toEqual(['u: stopped after 1.5 minutes'])
    expect(failed({ cut: true }, { failed: ['t'] }, '', ['u > a'])).toEqual(['t'])
    // Only a title.
    expect(failed({ code: 1 }, { failed: ['t: did not end'] })).toEqual(['t: did not end'])
    expect(() => failed({}, { tests: 0 })).toThrow('left no result')
  })

  test('reads a Vitest report, also of files that did not load, hold no test or were left out', () => {
    const json = JSON.stringify({ testResults: [
      { name: '/r/a.test.ts', status: 'failed', message: '', assertionResults: [{ status: 'passed', ancestorTitles: [], title: 'x' }, { status: 'failed', ancestorTitles: ['y'], title: 'z' }, { status: 'skipped', ancestorTitles: [], title: 's' }] },
      { name: '/r/b.test.ts', status: 'failed', message: 'Cannot find module', assertionResults: [] },
      { name: '/r/c.test.ts', status: 'failed', message: 'No test suite found in file /r/c.test.ts', assertionResults: [] },
    ] })
    expect(readVitestReport(json, '/r', ['a.test.ts', 'd.test.ts']))
      .toEqual({ tests: 2, ran: ['a.test.ts > x', 'a.test.ts > y > z'], failed: ['a.test.ts > y > z', 'b.test.ts: the file itself'], empty: ['d.test.ts', 'c.test.ts'], failures: {} })
  })

  test('reads the failures a stopped process had printed, and where it hangs', () => {
    const running = (name: string): string => `test ${name} has been running for over 60 seconds\n`
    expect(readCutRustOutput(`test m::a ... FAILED\n${running('m::b')}${running('m::c')}test m::b ... ok\n`, 'u'))
      .toEqual({ failed: ['u > m::a'], running: ['u > m::c'] })
    expect(readRustOutput(`test m::a ... FAILED\n${running('m::c')}`, 'u').failed).toEqual(['u > m::a', 'u > m::c: did not end'])
    // The name is the one of the JSON report above.
    expect(readCutVitestOutput(' \u001B[31m×\u001B[39m tests/a.test.ts > y > z 12ms\n', 'packages/one').failed).toEqual(['packages/one/tests/a.test.ts > y > z'])
    expect(readCutVitestOutput(' × my case.test.ts > y 12ms\n', '.').failed).toEqual(['my case.test.ts > y'])
    expect(readCutVitestOutput(' \u001B[31m×\u001B[39m a.test.ts\u001B[2m:4:3\u001B[22m\u001B[2m > \u001B[22my\u001B[32m 4\u001B[2mms\u001B[22m\u001B[39m\n', '.').failed).toEqual(['a.test.ts > y'])
    expect(readCutVitestOutput(' × a.test.ts > y > /a/../b\n', '.').failed).toEqual(['a.test.ts > y > /a/../b'])
  })

  test('a limit follows the first normal round that ended', () => {
    const [round] = rounds('u', [], 1)
    const took = (n: number, seconds: number, other: Partial<Result> = {}): Result => ({ ...round!, round: n, seconds, ...other })
    expect([limitFor([], false), limitFor([took(1, 10)], true), limitFor([took(1, 10)], false)]).toEqual([600, 480, 180])
    expect([limitFor([took(1, 100)], true), limitFor([took(1, 100), took(2, 230)], false)]).toEqual([1500, 500])
    expect([limitFor([took(1, 600, { hung: true })], true), limitFor([took(1, 9, { cut: true }), took(2, 90)], false)]).toEqual([600, 600])
  })

  test('shows the throttling counters and refuses another limit', () => {
    const stat = 'usage_usec 5\nnr_periods 40\nnr_throttled 31\nthrottled_usec 900\n'
    expect(readCpuStat(`/group\n50000 100000\n${stat}`)).toContain('nr_throttled 31 of nr_periods 40')
    expect(hasCpuLimit(`/group\n50000 100000\n${stat}`)).toBe(true)
    // A wrong limit is known too, so that it is not passed over.
    expect(hasCpuLimit('/group\nmax 100000\n')).toBe(true)
    // Stopped before the shell wrote everything.
    for (const early of ['', '/group\n', `/group\n${stat}`])
      expect(hasCpuLimit(early)).toBe(false)
    expect(() => readCpuStat(`/group\nmax 100000\n${stat}`)).toThrow('instead of "50000 100000"')
  })
})

function rounds(unit: string, failedIn: number[], count = 20): Result[] {
  return Array.from({ length: count }, (_, i) => ({ unit, round: i + 1, seconds: 1, tests: 3, failed: failedIn.includes(i + 1) ? ['t'] : [], empty: [], cut: false, hung: false }))
}

describe('turns and parts', () => {
  test('what was cut has its turn again, a program that hung has none left', () => {
    const cut = { ...rounds('u', [], 1)[0]!, round: 19, cut: true }
    const hung = { ...rounds('v', [], 1)[0]!, round: 4, hung: true }
    expect(turnsLeft(['u', 'v'], [...rounds('u', [], 18), cut, hung])).toEqual([{ unit: 'u', round: 19 }, { unit: 'u', round: 20 }])
  })

  test('a turn costs what its program needed, more in the slow round, and without a round the most', () => {
    const results = rounds('u', [], 1).map((r) => ({ ...r, seconds: 10 }))
    expect([3, 2].map((round) => costOf({ unit: 'u', round }, results))).toEqual([12, 96])
    expect(costOf({ unit: 'v', round: 3 }, results)).toBe(600)
  })

  test('deals every turn once, to as few jobs as end in time', () => {
    const results = ['u', 'v'].flatMap((unit) => rounds(unit, [], 2).map((r) => ({ ...r, seconds: 50 })))
    const turns = turnsLeft(['u', 'v'], results)
    const jobs = deal(turns, results, 1000)
    // 36 turns of 60 seconds.
    expect(jobs).toHaveLength(3)
    expect(jobs.map((j) => j.length)).toEqual([12, 12, 12])
    const order = (list: { unit: string, round: number }[]): string[] => list.map(({ unit, round }) => `${unit}${round}`).sort()
    expect(order(jobs.flat())).toEqual(order(turns))
    expect(deal(turns, results, 1e6)).toHaveLength(1)
    // Never more than twelve, though they may not end then.
    expect(deal(turns, results, 1)).toHaveLength(12)
    expect(deal(turns.slice(0, 2), results, 1)).toHaveLength(2)
    expect(deal([], results, 1)).toEqual([])
  })
})

describe('judge', () => {
  const selection: Selection = { chosen: { u: ['u'] }, unmatched: [], removed: [] }
  const first = (results: Result[], more: Partial<First> = {}): First => ({ started: 0, selection, units: { u: ['u'] }, parts: [], results, slowness: [], skipped: [], ...more })
  const verdict = (results: Result[], more?: Partial<First>): Verdict => judge(first(results, more), [], ['success', 'skipped'])
  const part = (results: Result[], broken?: string): Part => ({ results, slowness: [], skipped: [], ...broken === undefined ? {} : { broken } })
  const planned = { parts: [[{ unit: 'u', round: 19 }], [{ unit: 'u', round: 20 }]] }

  test('all done is green', () => {
    expect(verdict(rounds('u', []))).toMatchObject({ red: false, reasons: ['no failure in 20 rounds'] })
    const [one, two] = [19, 20].map((round) => part(rounds('u', []).filter((r) => r.round === round)))
    expect(judge(first(rounds('u', [], 18), planned), [one, two], ['success', 'success'])).toMatchObject({ red: false, reasons: ['no failure in 20 rounds'] })
  })

  test('no tests is green and says so', () => {
    expect(judge(first([], { selection: { ...selection, chosen: {} }, units: {} }), [], ['success', 'skipped'])).toMatchObject({ red: false, reasons: ['no new or changed tests'] })
  })

  test('time up is red and names what did not get its turn', () => {
    const cut: Result = { ...rounds('u', [], 1)[0]!, round: 18, cut: true }
    const { red, reasons, text } = verdict([...rounds('u', [], 17), cut, ...rounds('w', [], 19)], { units: { u: [], v: [], w: [] } })
    expect([red, reasons]).toEqual([true, ['incomplete: 0 of 20 rounds']])
    expect(text).toContain('u: round 18, 19, 20\nv: all rounds\nw: round 20\n')
    expect(verdict([...rounds('u', [], 17), cut, ...rounds('w', [], 19)], { units: { u: [], w: [] } }).reasons).toEqual(['incomplete: 17 of 20 rounds'])
  })

  test('time up before the build ended is red', () => {
    const { red, reasons, text } = verdict([], { units: {} })
    expect([red, reasons]).toEqual([true, ['incomplete: 0 of 20 rounds']])
    expect(text).toContain('u: all rounds\n')
  })

  test('a missing part is red, also the first', () => {
    const ran = first(rounds('u', [], 18), planned)
    expect(judge(ran, [part([{ ...rounds('u', [], 1)[0]!, round: 19 }]), undefined], ['success', 'failure'])).toMatchObject({ red: true, reasons: ['missing: part 2 of 2 left no result', 'incomplete: 19 of 20 rounds'] })
    expect(judge(undefined, [], ['cancelled', 'skipped'])).toMatchObject({ red: true, reasons: ['missing: the first part left no result'] })
  })

  test('a broken part is red and says why, also when only GitHub knows', () => {
    expect(judge(first(rounds('u', [], 18), planned), [part([], 'no build'), part([])], ['success', 'failure'])).toMatchObject({ red: true, reasons: ['broken: no build', 'incomplete: 18 of 20 rounds'] })
    for (const jobs of [['failure', 'skipped'], ['cancelled', 'skipped'], ['success', 'failure']])
      expect(judge(first(rounds('u', [])), [], jobs)).toMatchObject({ red: true, reasons: ['broken: a job before this one did not succeed, its log says why'] })
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 0 })))).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
  })

  test('a failure in one round is red and lists every round', () => {
    const { red, reasons, text } = verdict(rounds('u', [2, 7, 20]))
    expect([red, reasons]).toEqual([true, ['1 failed at least once']])
    expect(text).toContain('t: round 2 (slow), 7, 20\n')
    expect(text).not.toContain('Not run')
  })

  test('a failure in a round that was cut off counts too', () => {
    const results = rounds('u', [])
    expect(verdict([...results, { ...results[0]!, failed: ['t'], cut: true }]).reasons).toEqual(['1 failed at least once'])
  })

  test('a hang is a failure, not incomplete, and names the rounds that did not run because of it', () => {
    const hung: Result = { ...rounds('u', [], 1)[0]!, round: 8, tests: 0, seconds: 180, failed: ['u > a: stopped after 3 minutes'], hung: true }
    const { red, reasons, text } = verdict([...rounds('u', [], 7), hung, ...rounds('v', [])], { units: { u: [], v: [] }, skipped: Array.from({ length: 12 }, (_, i) => ({ unit: 'u', round: i + 9 })) })
    expect([red, reasons]).toEqual([true, ['1 failed at least once']])
    expect(text).toContain('```text\nu > a: stopped after 3 minutes in round 8\n```')
    expect(text).toContain('u: stopped after 3 minutes in round 8, not run because of it: round 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20\n')
    expect(text).not.toContain('Not run to the end')
    expect(text).toContain('after 3 minutes or 5 times its first normal round that ended, whichever is longer, in the slow round after 8 minutes or 15 times')
  })

  test('a hang in one part does not explain what another part left open', () => {
    const [last] = rounds('u', [], 1)
    const hung = { ...part([{ ...last!, round: 18, failed: ['u: stopped after 3 minutes'], hung: true }]), skipped: [{ unit: 'u', round: 19 }] }
    const { reasons, text } = judge(first(rounds('u', [], 17), planned), [hung, part([{ ...last!, round: 20, cut: true }])], ['success', 'success'])
    expect(reasons).toEqual(['incomplete: 19 of 20 rounds', '1 failed at least once'])
    expect(text).toContain('in round 18, not run because of it: round 19\n')
    expect(text).toContain('because the time was up, its job did not end or some of its tests did not run:\n\n```text\nu: round 20\n```')
  })

  test('a round that left out a test is not complete', () => {
    const { red, reasons, text } = verdict(rounds('u', []).map((r) => r.round === 2 ? { ...r, tests: 2 } : r))
    expect([red, reasons]).toEqual([true, ['incomplete: 19 of 20 rounds']])
    expect(text).toContain('u: round 2 (slow)\n')
    // As many tests in each round, but not the same.
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 1, ran: [r.round === 2 ? 'a' : 'b'] }))).reasons).toEqual(['incomplete: 0 of 20 rounds'])
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 2, ran: r.round === 2 ? ['a', 'a'] : ['a', 'b'] }))).reasons).toEqual(['incomplete: 0 of 20 rounds'])
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 2, ran: ['a', 'a'] }))).red).toBe(false)
  })

  test('names what ran no test beside others', () => {
    const none = rounds('v', []).map((r) => ({ ...r, tests: 0, empty: ['v'] }))
    const { red, reasons, text } = verdict([...rounds('u', []), ...none], { units: { u: [], v: [] } })
    expect([red, reasons]).toEqual([false, ['no failure in 20 rounds, but 1 of the chosen ran no test']])
    expect(text).toContain('**Ran no test**, although a changed file led to it:\n\n```text\nv\n```')
  })

  describe('a failure the base has too', () => {
    const way = (message: string): Failure => ({ target: 'u', test: 't', message })
    const failing = (...messages: string[]): Result[] => rounds('u', messages.map((_, i) => i + 3)).map((r) => r.failed.length > 0 ? { ...r, failures: { t: way(messages[r.round - 3]!) } } : r)
    const judged = (results: Result[], seen?: Record<string, string[]>): Verdict => judge(first(results), [], ['success', 'skipped'], seen)

    test('is offered for the comparison when nothing else is red', () => {
      expect(judged(failing('a', 'b')).comparable).toEqual({ t: [way('a'), way('b')] })
      expect(judged(failing('a').slice(0, 19)).comparable).toEqual({})
      // One that says nothing about why is red for certain.
      expect(judged([...failing('a').slice(0, 19), { ...failing('a')[19]!, failed: ['x'] }]).comparable).toEqual({})
    })

    test('is green and named first when it failed there in the same way', () => {
      const { red, reasons, text } = judged(failing('a', 'b'), { t: ['b', 'a', 'c'] })
      expect([red, reasons]).toEqual([false, ['no new failure in 20 rounds, 1 known']])
      expect(text).toMatch(/^\*\*Known failure\*\*, not from this PR\..*\n\n```text\nt: round 3, 4\n```/)
    })

    test.each([
      ['failed there in another way', { t: ['b'] }],
      ['failed there in only one of its ways', { t: ['a'] }],
      ['passed there', { t: [] }],
      ['was not run there', {}],
    ])('stays red when it %s', (_, seen) => {
      expect(judged(failing('a', 'c'), seen as Record<string, string[]>)).toMatchObject({ red: true, reasons: ['1 failed at least once'] })
    })

    test('does not hide a new one or a hang', () => {
      const results = failing('a')
      results[9]!.failed = ['new']
      expect(judged(results, { t: ['a'] })).toMatchObject({ red: true, reasons: ['1 failed at least once'] })
      expect(judged([...failing('a').slice(0, 19), { ...results[19]!, failed: ['u: stopped after 3 minutes'], hung: true }], { t: ['a'] }).red).toBe(true)
    })
  })
})

describe('the test itself', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
    // As in the job, where only the base has its packages.
    write('base', 'node_modules/typescript/index.js', `module.exports = require(${JSON.stringify(resolve(import.meta.dirname, '../../node_modules/typescript'))})`)
  })
  afterEach(() => rmSync(dir, { recursive: true }))
  function write(side: string, path: string, text: string): void {
    mkdirSync(dirname(join(dir, side, path)), { recursive: true })
    writeFileSync(join(dir, side, path), text)
  }
  // Where Vitest sees a test: at the place marked with `§`.
  const at = (marked: string): { line: number, column: number } => {
    const before = marked.slice(0, marked.indexOf('§')).split('\n')
    return { line: before.length, column: before.at(-1)!.length + 1 }
  }

  const rust = (body: string, other = ''): string => `#[cfg(test)]\nmod tests {\n    ${other}\n    #[test]\n    #[cfg(unix)]\n    fn it() {\n        ${body}\n    }\n}\n`
  const known = (target: string, test: string, now: string, base?: string): boolean => {
    const path = target.endsWith('/src') ? `${target}/deep/a.rs` : target
    write('now', path, now)
    if (base !== undefined)
      write('base', path, base)
    return mayBeKnown([{ target, test, message: '' }], join(dir, 'now'), join(dir, 'base'))
  }
  test.each([['crates/a/src', 'tests::it'], ['crates/a/tests/b.rs', 'it']])('Rust, %s', (target, name) => {
    expect(known(target, name, rust('a();'), rust('a();'))).toBe(true)
    // A changed neighbour and a changed helper.
    expect(known(target, name, rust('a();', '#[test]\n    fn it_too() { new() }'), rust('a();', 'fn helper() {}'))).toBe(true)
    expect(known(target, name, rust('b();'), rust('a();'))).toBe(false)
    expect(known(target, name, rust('a();').replace('#[cfg(unix)]', '#[ignore]'), rust('a();'))).toBe(false)
    expect(known(target, name, rust('a();'), rust('a();').replace('fn it(', 'fn old('))).toBe(false)
    // The end of a test with a brace in its signature is not certain.
    const generic = rust('a();').replace('fn it()', 'fn it() -> Result<(), E<{ 1 }>>')
    expect(known(target, name, generic.replace('a()', 'b()'), generic)).toBe(false)
    // Two modules with the same name, which swapped their tests.
    expect(known(target, name, rust('a();') + rust('b();'), rust('b();') + rust('a();'))).toBe(false)
  })
  test('Rust, a new file, or a test a macro makes', () => {
    expect(known('crates/a/tests/b.rs', 'it', rust('a();'))).toBe(false)
    expect(known('crates/a/tests/c.rs', 'made', rust('a();'), rust('a();'))).toBe(false)
  })

  test.each([
    ['describe(\'d\', () => {\n  §test(\'t\', () => { expect(1).toBe(2)\n    more()\n  })\n})', 'test(\'t\', () => { expect(1).toBe(2)\n    more()\n  })'],
    ['test.each([\n  1,\n]§)(\'t %s\', (n) => {\n  a(n)\n})\ntest(\'n\', () => {})', 'test.each([\n  1,\n])(\'t %s\', (n) => {\n  a(n)\n})'],
    ['test.skipIf(no)§(\'t\', () => a())', 'test.skipIf(no)(\'t\', () => a())'],
  ])('Vitest, the statement around %j', (marked, text) => {
    write('now', 'a.test.ts', marked.replace('§', ''))
    const failure = { target: 'a.test.ts', test: 't', message: '' }
    expect(testText({ ...failure, ...at(marked) }, join(dir, 'now'), join(dir, 'base'))).toBe(text)
    expect(testText(failure, join(dir, 'now'), join(dir, 'base'))).toBeUndefined()
    expect(testText({ ...failure, ...at(marked) }, join(dir, 'base'), join(dir, 'base'))).toBeUndefined()
  })

  test('Vitest, a first look at the base', () => {
    const marked = 'describe(\'d\', () => {\n  §test(\'t\', () => a())\n})'
    const now = marked.replace('§', '')
    write('now', 'a.test.ts', now)
    const look = (base?: string): boolean => {
      if (base !== undefined)
        write('base', 'a.test.ts', base)
      return mayBeKnown([{ target: 'a.test.ts', test: 'd t', message: '', ...at(marked) }], join(dir, 'now'), join(dir, 'base'))
    }
    expect(look()).toBe(false)
    expect(look(`const helper = 1\n${now}`)).toBe(true)
    expect(look(now.replace('a()', 'b()'))).toBe(false)
  })
})

describe('compare', () => {
  const way = (test: string, message: string): Failure => ({ target: 'u', test, message })
  const failed = { 'u > a': [way('a', 'one'), way('a', 'two')], 'u > b': [way('b', 'three')], 'v > a': [way('a', 'four')] }
  // The base, where each call of `take` gives the next result.
  async function onBase(results: (Partial<Result> | undefined)[], isSame = (): boolean => true): Promise<{ seen: object, calls: unknown[] }> {
    const calls: unknown[] = []
    const seen = await compare(failed, ['u', 'v'], [7, 2], async (unit, round, only) => {
      const next = results[calls.push([unit, round, only]) - 1]
      return next && { ...rounds(unit, [], 1)[0]!, round, ...next }
    }, isSame)
    return { seen, calls }
  }
  const failures = (name: string, message: string): Partial<Result> => ({ failures: { [name]: way('a', message) } })

  test('runs only the failed tests of each program, first in the rounds in which they failed, until all is seen', async () => {
    const { seen, calls } = await onBase([failures('u > a', 'two'), failures('u > b', 'three'), failures('u > a', 'one'), failures('v > a', 'four')])
    expect(seen).toEqual({ 'u > a': ['two', 'one'], 'u > b': ['three'], 'v > a': ['four'] })
    expect(calls).toEqual([['u', 7, ['a', 'b']], ['u', 2, ['a', 'b']], ['u', 1, ['a']], ['v', 7, ['a']]])
  })

  test('gives up after 20 rounds, when the time is up and after a hang', async () => {
    const { seen, calls } = await onBase(Array.from({ length: 40 }, () => ({})))
    expect([seen, calls.length]).toEqual([{}, 40])
    expect((await onBase([failures('u > a', 'one'), undefined, undefined])).seen).toEqual({ 'u > a': ['one'] })
    expect((await onBase([{ hung: true }, undefined])).calls).toHaveLength(2)
  })

  test('a test with another text on the base is not seen', async () => {
    expect((await onBase([failures('u > a', 'one'), undefined, undefined], () => false)).seen).toEqual({})
  })
})

test.each([
  ['a failure', { failed: ['t'] }, 1, 'Repeated tests: 1 failed at least once', '::error::1 failed at least once'],
  ['a round that did not end', { cut: true }, 1, 'Repeated tests: incomplete: 19 of 20 rounds', '::error::incomplete: 19 of 20 rounds'],
  ['nothing wrong', {}, 0, 'Repeated tests: no failure in 20 rounds', ''],
])('the summary after %s', (_, last, code, heading, error) => {
  const dir = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
  try {
    const results = [...rounds('u', [], 19), { ...rounds('u', [])[19]!, ...last }]
    const first: First = { started: 0, selection: { chosen: { u: ['u'] }, unmatched: [], removed: [] }, units: { u: ['u'] }, parts: [], results, slowness: [], skipped: [] }
    writeFileSync(join(dir, 'first.json'), JSON.stringify(first))
    const { status, stdout } = spawnSync(process.execPath, [resolve(import.meta.dirname, '../repeat-tests.ts'), 'summary', dir, 'success skipped'], { encoding: 'utf8', env: { ...process.env, GITHUB_STEP_SUMMARY: join(dir, 'summary.md') } })
    expect(status).toBe(code)
    expect(stdout).toContain(`### ${heading}\n`)
    expect(stdout).toContain(error)
    expect(stdout.includes('::error::')).toBe(code === 1)
  } finally {
    rmSync(dir, { recursive: true })
  }
})
