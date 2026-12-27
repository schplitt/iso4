import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'
import type { Result, Selection } from '../repeat-tests.js'
import { describeSelection, hasCpuLimit, limitFor, readCpuStat, readCutRustOutput, readCutVitestOutput, readRustOutput, readVitestReport, report, selectTests, testLines } from '../repeat-tests.js'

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
      .toEqual({ tests: 5, failed: ['u > m::a', 'u > m::b'], empty: [] })
    expect(readRustOutput('running 1 test\n', 'u')).toEqual({ tests: 0, failed: [], empty: [] })
    expect(readRustOutput('test a ... FAILED\n', 'u').failed).toEqual(['u > a'])
    expect(readRustOutput('test result: ok. 0 passed; 0 failed; 1 ignored;', 'u').empty).toEqual(['u'])
  })

  test('reads a Vitest report, also of files that did not load, hold no test or were left out', () => {
    const json = JSON.stringify({ testResults: [
      { name: '/r/a.test.ts', status: 'failed', message: '', assertionResults: [{ status: 'passed', ancestorTitles: [], title: 'x' }, { status: 'failed', ancestorTitles: ['y'], title: 'z' }, { status: 'skipped', ancestorTitles: [], title: 's' }] },
      { name: '/r/b.test.ts', status: 'failed', message: 'Cannot find module', assertionResults: [] },
      { name: '/r/c.test.ts', status: 'failed', message: 'No test suite found in file /r/c.test.ts', assertionResults: [] },
    ] })
    expect(readVitestReport(json, '/r', ['a.test.ts', 'd.test.ts']))
      .toEqual({ tests: 2, failed: ['a.test.ts > y > z', 'b.test.ts: the file itself'], empty: ['d.test.ts', 'c.test.ts'] })
  })

  test('reads the failures a stopped process had printed, and where it hangs', () => {
    const running = (name: string): string => `test ${name} has been running for over 60 seconds\n`
    expect(readCutRustOutput(`test m::a ... FAILED\n${running('m::b')}${running('m::c')}test m::b ... ok\n`, 'u'))
      .toEqual(['u > m::a', 'u > m::c: did not end'])
    // The name is the one of the JSON report above.
    expect(readCutVitestOutput(' \u001B[31m×\u001B[39m tests/a.test.ts > y > z 12ms\n', 'packages/one')).toEqual(['packages/one/tests/a.test.ts > y > z'])
    expect(readCutVitestOutput(' × my case.test.ts > y 12ms\n', '.')).toEqual(['my case.test.ts > y'])
    expect(readCutVitestOutput(' × a.test.ts > y > /a/../b\n', '.')).toEqual(['a.test.ts > y > /a/../b'])
  })

  const rounds = (unit: string, failedIn: number[], count = 20): Result[] =>
    Array.from({ length: count }, (_, i) => ({ unit, round: i + 1, seconds: 1, tests: 3, failed: failedIn.includes(i + 1) ? ['t'] : [], empty: [], cut: false, hung: false }))

  test('lists every round a test failed in', () => {
    const { heading, text } = report(['u'], rounds('u', [2, 7, 20]))
    expect(heading).toBe('Repeated tests: 1 failed at least once')
    expect(text).toContain('t: round 2 (slow), 7, 20\n')
    expect(text).not.toContain('Not run')
  })

  test('names what did not get its turn', () => {
    const cut: Result = { unit: 'u', round: 18, seconds: 9, tests: 0, failed: [], empty: [], cut: true, hung: false }
    const { heading, text } = report(['u', 'v'], [...rounds('u', [], 17), cut])
    expect(heading).toBe('Repeated tests: no failure in the rounds that ran')
    expect(text).toContain('u: round 18, 19, 20\nv: all rounds')
    expect(report(['u'], [{ ...cut, round: 1 }]).heading).toContain('nothing was measured')
  })

  test('lists the failure of a process that was stopped, and what ran no test beside others', () => {
    const cut: Result = { unit: 'u', round: 1, seconds: 9, tests: 0, failed: ['t'], empty: [], cut: true, hung: false }
    expect(report(['u'], [cut]).heading).toBe('Repeated tests: 1 failed at least once')
    const none = rounds('v', []).map((r) => ({ ...r, tests: 0, empty: ['v'] }))
    const { heading, text } = report(['u', 'v'], [...rounds('u', []), ...none])
    expect(heading).toBe('Repeated tests: no failure, but 1 of the chosen ran no test')
    expect(text).toContain('**Ran no test**, although a changed file led to it:\n\n```text\nv\n```')
  })

  test('a Vitest test that fails in a finished round and in one that was stopped counts once', () => {
    const json = JSON.stringify({ testResults: [{ name: '/r/p/a.test.ts', status: 'failed', message: '', assertionResults: [{ status: 'failed', ancestorTitles: ['y'], title: '/a/../b' }] }] })
    const [first] = rounds('u', [], 1)
    const cut = { ...first!, round: 2, tests: 0, failed: readCutVitestOutput(' × a.test.ts > y > /a/../b 3ms\n', 'p'), cut: true }
    expect(report(['u'], [{ ...first!, ...readVitestReport(json, '/r', ['p/a.test.ts']) }, cut]).text).toContain('```text\np/a.test.ts > y > /a/../b: round 1, 2 (slow)\n```')
  })

  test('a limit follows the first normal round that ended', () => {
    const [round] = rounds('u', [], 1)
    const took = (n: number, seconds: number, hung = false): Result => ({ ...round!, round: n, seconds, hung })
    expect([limitFor([], false), limitFor([took(1, 10)], true), limitFor([took(1, 10)], false)]).toEqual([600, 480, 180])
    expect([limitFor([took(1, 100)], true), limitFor([took(1, 100), took(2, 230)], false)]).toEqual([1500, 500])
    expect([limitFor([took(1, 600, true)], true), limitFor([took(1, 600, true), took(2, 90)], false)]).toEqual([480, 180])
    expect(limitFor([took(1, 600, true), took(3, 100)], false)).toBe(500)
  })

  test('names a program that took too long, and the limits', () => {
    const results = rounds('u', []).map((r) => r.round === 2 ? { ...r, tests: 0, seconds: 480, failed: ['u > a: did not end'], hung: true } : r)
    const { heading, text } = report(['u'], results)
    expect(heading).toBe('Repeated tests: 1 failed at least once')
    expect(text).toContain('u > a: did not end: round 2 (slow)\n')
    expect(text).toContain('The rest of its tests did not run in that round:\n\n```text\nu: round 2 (slow), after 480 s\n')
    expect(text).toContain('after 3 minutes or 5 times its first normal round that ended, whichever is longer, in the slow round after 8 minutes or 15 times')
    expect(text).not.toContain('Not run to the end')
  })

  test('is broken when the chosen files ran no test', () => {
    expect(() => report(['u'], rounds('u', []).map((r) => ({ ...r, tests: 0 })))).toThrow('ran no test')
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
