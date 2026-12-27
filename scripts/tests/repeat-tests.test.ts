import { execFileSync, spawn, spawnSync } from 'node:child_process'
import type { ChildProcess } from 'node:child_process'
import { once } from 'node:events'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import type { First, Outcome, Part, Result, Selection, Verdict } from '../repeat-tests.js'
import { costOf, deal, describeSelection, hasCpuLimit, judge, limitFor, readCpuStat, readCutRustOutput, readReporter, readRustOutput, readVitestReport, resultOf, selectTests, testLines, turnsLeft } from '../repeat-tests.js'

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

// What the reporter leaves when nothing failed.
const TOLD = { failed: [] as string[], ended: true }

describe('results', () => {
  test('reads the last summary of a Rust test program', () => {
    const inner = 'test result: ok. 9 passed; 0 failed; 0 ignored;'
    expect(readRustOutput(`test a ... FAILED\n\nfailures:\n\n---- a stdout ----\n${inner}\n    indented\n\n\nfailures:\n    m::a\n    m::b\n\ntest result: FAILED. 3 passed; 2 failed; 1 ignored; 0 measured\n`, 'u'))
      .toEqual({ tests: 5, failed: ['u > m::a', 'u > m::b'], empty: [] })
    expect(readRustOutput('running 1 test\n', 'u')).toEqual({ tests: 0, failed: [], empty: [] })
    expect(readRustOutput('test a ... FAILED\n', 'u').failed).toEqual(['u > a'])
    expect(readRustOutput('test result: ok. 0 passed; 0 failed; 1 ignored;', 'u').empty).toEqual(['u'])
    expect(readRustOutput('test result: FAILED. 3 passed; 1 failed;', 'u').failed).toEqual(['u: 1 failed'])
  })

  test('an error of a whole file counts beside its failed tests', () => {
    const json = JSON.stringify({ testResults: [{ name: '/r/a.test.ts', status: 'failed', message: 'late', assertionResults: [{ status: 'failed', ancestorTitles: [], title: 'z' }] }] })
    expect(readVitestReport(json, '/r', [], TOLD).failed).toEqual(['a.test.ts > z', 'a.test.ts: the file itself'])
  })

  describe('what the real Vitest leaves behind', () => {
    const root = resolve(import.meta.dirname, '../..')
    let dir: string
    let file: string
    beforeEach(() => {
      dir = mkdtempSync(join(root, 'scripts/tests/repeat-test-'))
      file = join(dir, 'a.test.ts').slice(root.length + 1)
    })
    afterEach(() => rmSync(dir, { recursive: true }))
    const start = (body: string, ...more: string[]): ChildProcess => {
      writeFileSync(join(root, file), `import { afterAll, beforeAll, describe, expect, test } from 'vitest'\n${body}`)
      return spawn(process.execPath, [join(root, 'node_modules/vitest/vitest.mjs'), 'run', file, '--reporter=json', `--reporter=${root}/scripts/repeat-reporter.ts`, '--includeTaskLocation', `--outputFile.json=${dir}/out.json`, ...more], { cwd: root, stdio: 'ignore', env: { ...process.env, REPEAT_FAILURES: join(dir, 'failures') } })
    }
    const reported = (): ReturnType<typeof readReporter> => readReporter(existsSync(join(dir, 'failures')) ? readFileSync(join(dir, 'failures'), 'utf8') : '', root, 'unit')
    const report = (): Outcome => readVitestReport(readFileSync(join(dir, 'out.json'), 'utf8'), root, [file], reported())
    const old = 'test(\'old\', () => { expect(1).toBe(2) })\n'

    test.each([
      ['a test', '', []],
      ['a suite before its tests', 'describe(\'d\', () => {\n  beforeAll(() => { throw new Error(\'early\') })\n  test(\'ok\', () => {})\n})', [' > d: an error in the suite, outside of its tests']],
      ['a suite after its tests', 'describe(\'d\', () => {\n  afterAll(() => { throw new Error(\'late\') })\n  test(\'ok\', () => {})\n})', [' > d: an error in the suite, outside of its tests']],
      ['a file', 'afterAll(() => { throw new Error(\'late\') })', [': the file itself']],
      ['nothing in particular', 'test(\'ok\', () => { void Promise.reject(new Error(\'loose\')) })', ['unit: an error outside of its tests']],
      ['a test that passes when it is tried again', 'let n = 0\ntest(\'d\', { retry: 1 }, () => { expect(n++).toBe(1) })', [' > d']],
      ['a test that leaves itself out when it is tried again', 'let n = 0\ntest(\'d\', { retry: 1 }, ({ skip }) => { if (n++) skip(); expect(1).toBe(2) })', [' > d']],
      ['none that is expected', 'test(\'d\', { fails: true, retry: 1 }, () => { expect(1).toBe(2) })', []],
    ])('an error in %s', async (_, body, more) => {
      const child = start(`${old}${body}`)
      const [code] = await once(child, 'exit') as [number]
      const { failed } = resultOf('unit', 1, { code, seconds: 1, cut: false, hung: false }, report)
      expect(reported().ended).toBe(true)
      expect(failed).toEqual([`${file} > old`, ...more.map((m) => m.startsWith('unit') ? m : `${file}${m}`)])
    }, 60_000)

    const text = (more: string): string => `throw new Error('No test suite found${more}')`
    test.each([
      ['a file without a test', '', [': the file itself']],
      ['a file with an empty suite', 'describe(\'d\', () => {})', [' > d: an error in the suite, outside of its tests', ': the file itself']],
      ['an error after its tests that reads like the one for a file without a test', `test('ok', () => {})\nafterAll(() => { ${text(' for x')} })`, [': the file itself']],
      ['an error while it loads that reads the same as that one', text(' in file \' + import.meta.filename + \''), [': the file itself']],
    ])('%s is a failure', async (_, body, names) => {
      const [code] = await once(start(body), 'exit') as [number]
      expect(code).toBe(1)
      const all = names.map((n) => `${file}${n}`).sort()
      expect(resultOf('unit', 1, { code, seconds: 1, cut: false, hung: false }, report).failed.sort()).toEqual(all)
      // Both know it, each on its own.
      expect(reported().failed.sort()).toEqual(all)
    }, 60_000)

    test('a setup of all files that throws is a failure', async () => {
      writeFileSync(join(dir, 'setup.ts'), 'export default () => { throw new Error(\'planted\') }\n')
      writeFileSync(join(dir, 'vitest.config.ts'), `export default { test: { globalSetup: ['${dir}/setup.ts'] } }\n`)
      const [code] = await once(start('test(\'ok\', () => {})', `--config=${dir}/vitest.config.ts`), 'exit') as [number]
      expect(code).toBe(1)
      expect(resultOf('unit', 1, { code, seconds: 1, cut: false, hung: false }, report).failed).toEqual([`${file}: not in the report of Vitest`])
    }, 60_000)

    test('a file whose tests are all skipped is no failure', async () => {
      const [code] = await once(start('test.skip(\'s\', () => {})\ntest.todo(\'t\')'), 'exit') as [number]
      expect(resultOf('unit', 1, { code, seconds: 1, cut: false, hung: false }, report)).toMatchObject({ code: 0, tests: 0, failed: [], empty: [file] })
      expect(reported().ended).toBe(true)
    }, 60_000)

    test('a file that nobody chose does not count as run, but its failures do', async () => {
      const chosen = 'test.skip(\'s\', () => {})'
      // Vitest takes every path that contains the one it is given.
      writeFileSync(join(root, `${file}x`), 'import { test } from \'vitest\'\nfor (const skip of [true, false]) test.skipIf(skip)(\'other\', () => {})\n')
      let [code] = await once(start(chosen), 'exit') as [number]
      expect(resultOf('unit', 1, { code, seconds: 1, cut: false, hung: false }, report)).toMatchObject({ code: 0, tests: 0, ran: [], failed: [], empty: [file] })
      writeFileSync(join(root, `${file}x`), 'import { test } from \'vitest\'\ntest(\'other\', () => { throw new Error(\'planted\') })\n')
      ;[code] = await once(start(chosen), 'exit') as [number]
      expect(resultOf('unit', 1, { code, seconds: 1, cut: false, hung: false }, report).failed).toEqual([`${file}x > other`])
    }, 60_000)

    test('what failed is known when it is stopped while another test still runs', async () => {
      const child = start(`${old}describe('early', () => {
  beforeAll(() => { throw new Error('early') })
  test('a', () => {})
})
describe('late', () => {
  afterAll(() => { throw new Error('late') })
  test('b', () => { void Promise.reject(new Error('loose')) })
})
// Vitest can hold back what happened until something else happens at least 100 ms later.
const pause = () => new Promise((done) => setTimeout(done, 300))
test('pause', pause)
let n = 0
test('slow', { retry: 1, timeout: 60_000 }, async () => { await pause(); if (n++ === 0) throw new Error('first'); return new Promise(() => {}) })`)
      const all = [`${file} > early: an error in the suite, outside of its tests`, `${file} > late: an error in the suite, outside of its tests`, `${file} > old`, `${file} > slow`, 'unit: an error outside of its tests']
      try {
        await vi.waitFor(() => expect(reported().failed.sort()).toEqual(all), 50_000)
      } finally {
        child.kill('SIGKILL')
        await once(child, 'exit')
      }
      expect(existsSync(join(dir, 'out.json'))).toBe(false)
      expect(reported().ended).toBe(false)
      const cut = resultOf('unit', 1, { code: null, seconds: 1, cut: true, hung: false }, () => ({ tests: 0, empty: [], failed: reported().failed }))
      expect([...cut.failed].sort()).toEqual(all)
    }, 60_000)
  })

  test('reads what the reporter wrote, each failure once and without a line that was cut off', () => {
    const lines = '["/r/a.test.ts"," > x"]\n["/r/a.test.ts"," > x"]\n["",": loose"]\n'
    expect(readReporter(`${lines}["/r/b.te`, '/r', 'u')).toEqual({ failed: ['a.test.ts > x', 'u: loose'], ended: false })
    expect(readReporter(`${lines}"end"\n`, '/r', 'u')).toEqual({ failed: ['a.test.ts > x', 'u: loose'], ended: true })
    for (const early of ['', lines, '"end"', '"end"\n["/r/a.test.ts"," > x"]\n'])
      expect(readReporter(early, '/r', 'u').ended).toBe(false)
  })

  test('what a process did, by how it ended', () => {
    const done = { code: 0, seconds: 90, cut: false, hung: false }
    const failed = (ended: Partial<Pick<Result, 'code' | 'cut' | 'hung'>>, outcome: object = {}, running: string[] = []): string[] => resultOf('u', 3, { ...done, ...ended }, () => ({ tests: 2, failed: [], empty: [], ...outcome, running })).failed
    expect(failed({})).toEqual([])
    expect(failed({ code: 139 })).toEqual(['u: ended with signal 11'])
    expect(failed({ code: 1 })).toEqual(['u: ended with exit code 1'])
    expect(failed({ code: 1 }, { failed: ['t'] })).toEqual(['t'])
    expect(failed({ code: null })).toEqual(['u: ended with a signal'])
    // Nothing explains an exit code away.
    expect(failed({ code: 1 }, { tests: 0, empty: ['a'] })).toEqual(['u: ended with exit code 1'])
    expect(failed({}, { tests: 0, empty: ['a'] })).toEqual([])
    // A test that ran for long is a failure when its program had to be stopped, not when the job's time was up.
    expect(failed({ hung: true }, { failed: ['t'] }, ['u > a'])).toEqual(['t', 'u > a: stopped after 1.5 minutes'])
    expect(failed({ hung: true })).toEqual(['u: stopped after 1.5 minutes'])
    expect(failed({ cut: true }, { failed: ['t'] }, ['u > a'])).toEqual(['t'])
    // Only a title.
    expect(failed({ code: 1 }, { failed: ['t: did not end'] })).toEqual(['t: did not end'])
    expect(failed({}, { tests: 0 })).toEqual(['u: left no result'])
    expect(resultOf('u', 3, done, () => JSON.parse('{') as never).failed).toEqual([expect.stringMatching(/^u: its result cannot be read: ./)])
  })

  test('reads a Vitest report, also of files that did not load, hold no test or were left out', () => {
    const json = JSON.stringify({ success: false, testResults: [
      { name: '/r/a.test.ts', status: 'failed', message: '', assertionResults: [{ status: 'passed', ancestorTitles: [], title: 'x' }, { status: 'failed', ancestorTitles: ['y'], title: 'z' }, { status: 'skipped', ancestorTitles: [], title: 's' }] },
      { name: '/r/b.test.ts', status: 'failed', message: 'Cannot find module', assertionResults: [] },
      { name: '/r/c.test.ts', status: 'failed', message: 'No test suite found in file /r/c.test.ts', assertionResults: [] },
    ] })
    expect(readVitestReport(json, '/r', ['a.test.ts', 'd.test.ts'], TOLD))
      .toEqual({ tests: 2, ran: ['a.test.ts > x (undefined:undefined) 1', 'a.test.ts > y > z (undefined:undefined) 1'], failed: ['d.test.ts: not in the report of Vitest', 'a.test.ts > y > z', 'b.test.ts: the file itself', 'c.test.ts: the file itself'], empty: [] })
    const one = (status: string, more: object = {}, tests: string[] = []): string[] => readVitestReport(JSON.stringify({ success: true, testResults: [{ name: '/r/a.test.ts', status, message: '', assertionResults: tests.map((t) => ({ status: t, ancestorTitles: [], title: 'x' })) }], ...more }), '/r', ['a.test.ts'], TOLD).failed
    expect(one('passed', {}, ['passed'])).toEqual([])
    expect(one('passed')).toEqual(['a.test.ts: holds no test'])
    expect(one('passed', {}, ['pending'])).toEqual(['a.test.ts > x'])
    expect(one('pending', {}, ['passed'])).toEqual(['a.test.ts: the file itself'])
    expect(one('passed', { success: false }, ['passed'])).toEqual(['Vitest reports a failure without a name'])
  })

  test('tells tests with one title apart by their place, and is red when that is not enough', () => {
    const report = (...tests: [string, number][]): object => {
      const assertionResults = tests.map(([status, line]) => ({ status, ancestorTitles: [], title: 'x', location: { line, column: 1 } }))
      const { ran, failed } = readVitestReport(JSON.stringify({ success: true, testResults: [{ name: '/r/a.test.ts', status: 'passed', message: '', assertionResults }] }), '/r', ['a.test.ts'], TOLD)
      return { ran, failed }
    }
    expect(report(['passed', 2], ['skipped', 3])).toEqual({ ran: ['a.test.ts > x (2:1) 1'], failed: [] })
    expect(report(['skipped', 2], ['passed', 3])).toEqual({ ran: ['a.test.ts > x (3:1) 1'], failed: [] })
    expect(report(['passed', 2], ['passed', 2])).toEqual({ ran: ['a.test.ts > x (2:1) 1', 'a.test.ts > x (2:1) 2'], failed: [] })
    expect(report(['skipped', 2], ['skipped', 2])).toEqual({ ran: [], failed: [] })
    expect(report(['passed', 2], ['skipped', 2])).toMatchObject({ failed: ['a.test.ts > x (2:1): only some of the tests with this name ran, and there is no telling which'] })
  })

  test('a file that two projects run is red when only one of them ran a test', () => {
    const report = (...states: string[]): Outcome => readVitestReport(JSON.stringify({ success: true, testResults: states.map((status) => ({ name: '/r/a.test.ts', status: 'passed', message: '', assertionResults: [{ status, ancestorTitles: [], title: 'x', location: { line: 2, column: 1 } }] })) }), '/r', ['a.test.ts'], TOLD)
    expect(report('passed', 'passed')).toMatchObject({ tests: 2, failed: [], empty: [] })
    expect(report('skipped', 'skipped')).toMatchObject({ tests: 0, failed: [], empty: ['a.test.ts'] })
    for (const states of [['passed', 'skipped'], ['skipped', 'passed']])
      expect(report(...states).failed).toEqual(['a.test.ts > x (2:1): only some of the tests with this name ran, and there is no telling which'])
  })

  test('reads the failures a stopped process had printed, and where it hangs', () => {
    const running = (name: string): string => `test ${name} has been running for over 60 seconds\n`
    expect(readCutRustOutput(`test m::a ... FAILED\n${running('m::b')}${running('m::c')}test m::b ... ok\n`, 'u'))
      .toEqual({ failed: ['u > m::a'], running: ['u > m::c'] })
    expect(readCutRustOutput('half a linetest m::a - should panic ... FAILED\n', 'u').failed).toEqual(['u > m::a'])
    expect(readRustOutput(`test m::a ... FAILED\n${running('m::c')}`, 'u').failed).toEqual(['u > m::a', 'u > m::c: did not end'])
  })

  test('a limit follows the first normal round that ended', () => {
    const [round] = rounds('u', [], 1)
    const took = (n: number, seconds: number, other: Partial<Result> = {}): Result => ({ ...round!, round: n, seconds, ...other })
    expect([limitFor([], false), limitFor([took(1, 10)], true), limitFor([took(1, 10)], false)]).toEqual([600, 480, 180])
    expect([limitFor([took(1, 100)], true), limitFor([took(1, 100), took(2, 230)], false)]).toEqual([1500, 500])
    expect([limitFor([took(1, 600, { hung: true })], true), limitFor([took(1, 9, { cut: true }), took(2, 90)], false)]).toEqual([Infinity, 600])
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
  return Array.from({ length: count }, (_, i) => ({ unit, round: i + 1, code: 0, seconds: 1, tests: 3, failed: failedIn.includes(i + 1) ? ['t'] : [], empty: [], cut: false, hung: false }))
}

describe('turns and parts', () => {
  test('what was cut or hung has no second turn, and a program that hung has none left', () => {
    const cut = { ...rounds('u', [], 1)[0]!, round: 19, cut: true }
    const hung = { ...rounds('v', [], 1)[0]!, round: 4, hung: true }
    expect(turnsLeft(['u', 'v'], [...rounds('u', [], 18), cut, hung])).toEqual([{ unit: 'u', round: 20 }])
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

  // Every way a process can end, with everything its report could say.
  const VITEST = { name: '/r/a.test.ts', status: 'passed', message: '', assertionResults: [{ status: 'passed', ancestorTitles: [], title: 'x' }] }
  const vitest = (json: unknown, told = TOLD) => () => readVitestReport(typeof json === 'string' ? json : JSON.stringify(json), '/r', ['a.test.ts'], told)
  const reports: [string, () => Outcome, boolean][] = [
    ['a fine report', vitest({ success: true, testResults: [VITEST] }), true],
    ['a fine report without the end of the failures', vitest({ success: true, testResults: [VITEST] }, { failed: [], ended: false }), false],
    ['a fine report beside a failed try', vitest({ success: true, testResults: [VITEST] }, { failed: ['a.test.ts > x'], ended: true }), false],
    ['a fine output of Rust', () => readRustOutput('test result: ok. 3 passed; 0 failed;', 'u'), true],
    ['a failure', vitest({ success: false, testResults: [{ ...VITEST, status: 'failed', assertionResults: [{ ...VITEST.assertionResults[0], status: 'failed' }] }] }), false],
    ['a failure of Rust', () => readRustOutput('test result: FAILED. 3 passed; 1 failed;', 'u'), false],
    ['a file without a test', vitest({ success: false, testResults: [{ ...VITEST, status: 'failed', message: 'No test suite found in file /r/a.test.ts', assertionResults: [] }] }), false],
    ['no files', vitest({ success: false, testResults: [] }), false],
    ['no files, but success', vitest({ success: true, testResults: [] }), false],
    ['only skipped tests', vitest({ success: true, testResults: [{ ...VITEST, assertionResults: [{ ...VITEST.assertionResults[0], status: 'skipped' }] }] }), false],
    ['no JSON', vitest('{"testRes'), false],
    ['another JSON', vitest({ numFailedTests: 0 }), false],
    ['no output', () => readRustOutput('', 'u'), false],
    ['no report', () => readFileSync('/gone', 'utf8') as never, false],
    ['a report that claims more than it may', () => ({ tests: 3, failed: [], empty: [], code: 0, cut: false, hung: false, unit: 'v', round: 1 }), true],
  ]
  const ends = [0, 1, 2, 101, 127, 134, 137, 139, null].flatMap((code) => [[false, false], [true, false], [false, true]].map(([cut, hung]) => ({ code, cut: cut!, hung: hung!, seconds: 1 })))
  test.each(reports)('green needs exit code 0 in every round: %s', (_, read, fine) => {
    for (const end of ends) {
      const good = fine && end.code === 0 && !end.cut && !end.hung
      const results = rounds('u', []).map(({ round }) => resultOf('u', round, end, read))
      expect([end, verdict(results).red]).toEqual([end, !good])
      // One such round, also beside another program that is fine.
      const units = { units: { u: ['u'], v: ['v'] } }
      expect([end, verdict([...rounds('u', []).map((r) => r.round === 7 ? results[6]! : { ...r, tests: fine ? results[6]!.tests : 3 }), ...rounds('v', [])], units).red]).toEqual([end, !good])
      // And with a good result for the same round.
      expect(verdict([...rounds('u', []), results[6]!]).red).toBe(true)
    }
  })

  test('a result that says nothing wrong is still red without exit code 0', () => {
    for (const other of [{ code: 1 }, { code: null }, { code: undefined as never }, { hung: true }])
      expect(verdict(rounds('u', []).map((r) => r.round === 20 ? { ...r, ...other } : r))).toMatchObject({ red: true, reasons: ['broken: not every program ended every round with exit code 0'] })
  })

  test('a chosen file that no program runs is red', () => {
    expect(verdict(rounds('u', []), { selection: { ...selection, chosen: { u: ['u'], w: ['w'] } } })).toMatchObject({ red: true, reasons: ['broken: not every program ended every round with exit code 0'] })
  })

  test('no tests is green and says so', () => {
    expect(judge(first([], { selection: { ...selection, chosen: {} }, units: {} }), [], ['success', 'skipped'])).toMatchObject({ red: false, reasons: ['no new or changed tests found'] })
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
    expect(judge(undefined, [], ['cancelled', 'skipped'])).toMatchObject({ red: true, reasons: ['missing: the first part left no result', 'incomplete: 0 of 20 rounds'] })
  })

  test('a broken part is red and says why, also when only GitHub knows', () => {
    expect(judge(first(rounds('u', [], 18), planned), [part([], 'no build'), part([])], ['success', 'failure'])).toMatchObject({ red: true, reasons: ['broken: no build', 'incomplete: 18 of 20 rounds'] })
    for (const jobs of [['failure', 'skipped'], ['cancelled', 'skipped'], ['skipped', 'skipped'], ['success', 'failure'], ['success', ''], []])
      expect(judge(first(rounds('u', [])), [], jobs)).toMatchObject({ red: true, reasons: ['broken: a job before this one did not succeed, its log says why'] })
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 0 })))).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
  })

  test('a failure in one round is red and lists every round', () => {
    const { red, reasons, text } = verdict(rounds('u', [2, 7, 20]))
    expect([red, reasons]).toEqual([true, ['1 failed at least once']])
    expect(text).toContain('t: round 2 (slow), 7, 20\n')
    expect(text).not.toContain('Not run')
  })

  test('a round that was cut off never counts, also when it passes in another job', () => {
    const [last] = rounds('u', [], 1)
    const cut = { ...last!, round: 19, tests: 0, failed: ['t'], cut: true }
    const { red, reasons, text } = judge(first([...rounds('u', [], 18), cut], planned), [part([{ ...last!, round: 19 }]), part([{ ...last!, round: 20 }])], ['success', 'success'])
    expect([red, reasons]).toEqual([true, ['incomplete: 19 of 20 rounds', '1 failed at least once']])
    expect(text).toContain('t: round 19\n')
    // Vitest may not have told a failure yet, such as one of a test that still cleans up.
    expect(judge(first([...rounds('u', [], 18), { ...cut, failed: [] }], planned), [part([{ ...last!, round: 19 }]), part([{ ...last!, round: 20 }])], ['success', 'success'])).toMatchObject({ red: true, reasons: ['incomplete: 19 of 20 rounds'] })
    // The same test in a cut round and in one that ended is one failure.
    expect(verdict([...rounds('u', [7]), cut])).toMatchObject({ red: true, reasons: ['incomplete: 19 of 20 rounds', '1 failed at least once'], text: expect.stringContaining('t: round 7, 19\n') })
    // A cut round alone is not a round.
    expect(verdict([...rounds('u', [], 19), { ...cut, round: 20, failed: [] }]).reasons).toEqual(['incomplete: 19 of 20 rounds'])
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
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: r.round === 2 ? 1 : 2, ran: r.round === 2 ? ['a (1:1) 1'] : ['a (1:1) 1', 'b (2:1) 1'] }))).text).toContain('```text\nb (2:1): round 2 (slow)\n```')
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 2, ran: r.round === 2 ? ['a 1', 'a 2'] : ['a 1', 'b 1'] }))).reasons).toEqual(['incomplete: 0 of 20 rounds'])
    expect(verdict(rounds('u', []).map((r) => ({ ...r, tests: 2, ran: ['a 1', 'a 2'] }))).red).toBe(false)
  })

  test('names what ran no test beside others', () => {
    const none = rounds('v', []).map((r) => ({ ...r, tests: 0, empty: ['v'] }))
    const { red, reasons, text } = verdict([...rounds('u', []), ...none], { units: { u: ['u'], v: ['v'] } })
    expect([red, reasons]).toEqual([false, ['no failure in 20 rounds, but 1 of the chosen ran no test']])
    expect(text).toContain('**Ran no test**, although a changed file led to it:\n\n```text\nv\n```')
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

test('a part without the program of its turn is red', () => {
  const dir = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
  try {
    const run = (...args: string[]): { status: number | null, stdout: string } => spawnSync(process.execPath, [resolve(import.meta.dirname, '../repeat-tests.ts'), ...args], { encoding: 'utf8', env: { ...process.env, GITHUB_STEP_SUMMARY: '' } })
    const first: First = { started: 0, selection: { chosen: { u: ['u'] }, unmatched: [], removed: [] }, units: { u: ['scripts/tests/repeat-tests.test.ts'] }, parts: [[{ unit: 'u', round: 20 }]], results: rounds('u', [], 19), slowness: [], skipped: [] }
    writeFileSync(join(dir, 'first.json'), JSON.stringify(first))
    expect(run('part', dir, '1', `${Math.ceil(Date.now() / 1000) + 60}`)).toMatchObject({ status: 1, stdout: expect.stringContaining('::error::broken: this job did not build u') as string })
    expect(run('summary', dir, 'success failure')).toMatchObject({ status: 1, stdout: expect.stringContaining('### Repeated tests: broken: this job did not build u, incomplete: 19 of 20 rounds') as string })
  } finally {
    rmSync(dir, { recursive: true })
  }
})
