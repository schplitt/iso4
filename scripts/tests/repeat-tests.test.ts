import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import process from 'node:process'
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'
import type { First, Part, Result, Selection, Told, Unit, Verdict } from '../repeat-tests.js'
import { cargoArgs, costOf, deal, describeSelection, foundNothing, hasCpuLimit, judge, limitFor, programsIn, readCpuStat, readRustResult, readVitestResult, resultOf, rustUnit, selectTests, turnsLeft, vitestUnit, withResult } from '../repeat-tests.js'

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
      'crates/one/src/part.rs': 'pub fn product() -> u32 {\n    1\n}\n',
      'crates/one/src/table.bin': '1\n',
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
      direct: ['crates/one/tests/new.rs', 'packages/one/tests/new.test.ts', 'scripts/tests/tool.test.ts'],
      unmatched: [],
      removed: [],
    })
  })

  test('a changed body', () => {
    commit({ 'packages/one/tests/a.test.ts': tsTest('test(\'a\', () => { void 1 })') })
    expect(select().chosen).toEqual({ 'packages/one/tests/a.test.ts': ['packages/one/tests/a.test.ts'] })
  })

  test.each([
    ['product code', { 'crates/one/src/part.rs': 'pub fn product() -> u32 {\n    2 - 1\n}\n' }],
    ['a new file', { 'crates/one/src/deep/new.rs': 'fn a() {}\n' }],
    ['a file that is not Rust', { 'crates/one/src/table.bin': '2\n' }],
    ['a file without an ending', { 'crates/one/src/LICENSE': 'text\n' }],
    ['a text', { 'crates/one/src/README.md': 'text\n' }],
    ['a deleted file', { 'crates/one/src/part.rs': null }],
  ] as [string, Record<string, string | null>][])('any change inside src chooses all tests in there: %s', (_, files) => {
    commit(files)
    expect(select()).toEqual({ chosen: { 'crates/one/src': Object.keys(files) }, direct: [], unmatched: [], removed: [] })
    expect(foundNothing(select())).toBe(false)
  })

  test('a file that moves out of a crate chooses the crate it left and the one it came to', () => {
    commit({ 'crates/two/Cargo.toml': '[package]\n', 'crates/two/src/lib.rs': 'fn a() {}\n' })
    git('checkout', '-qb', 'next')
    git('mv', 'crates/one/src/part.rs', 'crates/two/src/part.rs')
    git('commit', '-qm', 'move')
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['crates/one/src', 'crates/two/src'])
  })

  test('a file that moves from src to tests chooses both', () => {
    commit({ 'crates/one/src/whole.rs': '#[test]\nfn moved() {}\n' })
    git('checkout', '-qb', 'next')
    git('mv', 'crates/one/src/whole.rs', 'crates/one/tests/moved.rs')
    git('commit', '-qm', 'move')
    expect(select('pr')).toEqual({ chosen: { 'crates/one/src': ['crates/one/src/whole.rs'], 'crates/one/tests/moved.rs': ['crates/one/tests/moved.rs'] }, direct: ['crates/one/tests/moved.rs'], unmatched: [], removed: [] })
  })

  test('a deleted crate leaves nothing to repeat', () => {
    commit({ 'crates/gone/Cargo.toml': '[package]\n', 'crates/gone/README.md': 'text\n', 'crates/gone/src/lib.rs': 'fn a() {}\n' })
    git('checkout', '-qb', 'next')
    commit({ 'crates/gone/Cargo.toml': null, 'crates/gone/src/lib.rs': null })
    expect(select('pr')).toEqual({ chosen: {}, direct: [], unmatched: [], removed: ['crates/gone/src/lib.rs'] })
  })

  test('a src without its Cargo.toml is chosen, so that the build fails', () => {
    commit({ 'crates/none/src/lib.rs': '#[test]\nfn a() {}\n' })
    expect(select()).toEqual({ chosen: { 'crates/none/src': ['crates/none/src/lib.rs'] }, direct: [], unmatched: [], removed: [] })
  })

  test('test data that moves out of src and that nothing uses is named', () => {
    commit({ 'crates/one/src/rows.txt': '1\n2\n3\n' })
    git('checkout', '-qb', 'next')
    mkdirSync(join(repo, 'packages/one/tests/data'))
    git('mv', 'crates/one/src/rows.txt', 'packages/one/tests/data/rows.txt')
    git('commit', '-qm', 'move')
    expect(select('pr')).toEqual({ chosen: { 'crates/one/src': ['crates/one/src/rows.txt'] }, direct: [], unmatched: ['packages/one/tests/data/rows.txt'], removed: [] })
  })

  test('test data inside src also chooses the files in tests that use it', () => {
    commit({ 'crates/one/src/testdata/rows.txt': '1\n', 'crates/one/tests/rows.rs': '#[test]\nfn rows() { include_str!("../src/testdata/rows.txt"); }\n' })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/src/testdata/rows.txt': '2\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['crates/one/src', 'crates/one/tests/rows.rs'])
    expect(select('pr').direct).toEqual(['crates/one/tests/rows.rs'])
    git('checkout', '-qb', 'last')
    commit({ 'crates/one/src/tests/data/unused.txt': '1\n' })
    expect(select('next')).toEqual({ chosen: { 'crates/one/src': ['crates/one/src/tests/data/unused.txt'] }, direct: [], unmatched: ['crates/one/src/tests/data/unused.txt'], removed: [] })
  })

  test('a test module in a folder tests inside src does not count as a changed test file', () => {
    commit({ 'crates/one/src/lib.rs': '#[cfg(test)]\nmod tests;\n', 'crates/one/src/tests/mod.rs': '#[test]\nfn a() {}\n' })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/src/tests/mod.rs': '#[test]\nfn b() {}\n', 'crates/one/tests/alone.rs': '#[test]\n#[ignore]\nfn c() {}\n' })
    expect(select('pr')).toEqual({ chosen: { 'crates/one/src': ['crates/one/src/tests/mod.rs'], 'crates/one/tests/alone.rs': ['crates/one/tests/alone.rs'] }, direct: ['crates/one/tests/alone.rs'], unmatched: [], removed: [] })
  })

  test('product code outside of a crate\'s src chooses nothing', () => {
    commit({
      'packages/one/src/index.ts': 'export const a = 2\n',
      'crates/one/Cargo.toml': '[package]\nname = "one"\n',
      'crates/one/build.rs': 'fn main() {}\n',
      'crates/src/notes.rs': 'text\n',
      'README.md': 'text\n',
      'crates/one/tests/README.md': 'text\n',
    })
    expect(select()).toEqual({ chosen: {}, direct: [], unmatched: [], removed: [] })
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

  test('a change in a crate with the feature test-support chooses the tests of all crates that name it', () => {
    commit({
      'crates/one/Cargo.toml': '[features]\ntest-support = []\n',
      'crates/two/Cargo.toml': 'one = { features = ["test-support"] }\n',
      'crates/two/src/main.rs': 'fn main() {}\n',
      'crates/two/tests/two.rs': '#[test]\nfn two() {}\n',
      'crates/three/Cargo.toml': '[package]\n',
      'crates/three/src/lib.rs': '\n',
    })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/src/part.rs': 'pub fn value() -> u32 { 1 }\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['crates/one/src', 'crates/one/tests/alone.rs', 'crates/one/tests/whole.rs', 'crates/two/src', 'crates/two/tests/two.rs'])
    git('checkout', '-qb', 'last')
    commit({ 'crates/two/src/main.rs': 'fn main() { }\n' })
    expect(Object.keys(select('next').chosen)).toEqual(['crates/two/src'])
    commit({ 'crates/two/Cargo.toml': 'one = { features = [\n  "a",\n  \'test-support\',\n] }\n' })
    commit({ 'crates/two/src/main.rs': 'fn main() {  }\n' })
    expect(Object.keys(select('HEAD~1').chosen)).toEqual(['crates/two/src'])
    // The other ways to write the same.
    for (const [i, toml] of ['[features]\n  "test-support" = []\n', 'features = { \'test-support\' = [] }\n', '[dependencies.test-support]\noptional = true\n', '[features]\n"test\\u002dsupport" = []\n', '[features]\n# default-features = [\ntest-support = []\n'].entries()) {
      commit({ 'crates/one/Cargo.toml': toml })
      git('checkout', '-qb', `toml${i}`)
      commit({ 'crates/one/src/part.rs': `pub fn value() -> u32 { ${i} + 2 }\n` })
      expect(Object.keys(select('HEAD~1').chosen)).toContain('crates/two/tests/two.rs')
    }
    commit({ 'crates/two/Cargo.toml': 'one = { features = ["test\\u002dsupport"] }\n' })
    commit({ 'crates/one/src/part.rs': 'pub fn value() -> u32 { 9 }\n' })
    expect(Object.keys(select('HEAD~1').chosen)).toContain('crates/two/tests/two.rs')
    // Also when nothing is left in `src`.
    commit({ 'crates/one/src/lib.rs': null, 'crates/one/src/part.rs': null, 'crates/one/src/support.rs': null, 'crates/one/src/table.bin': null })
    expect(Object.keys(select('HEAD~1').chosen)).toEqual(expect.arrayContaining(['crates/one/src', 'crates/two/tests/two.rs']))
  })

  test('a helper directly in tests chooses its users, and itself only with a test of its own', () => {
    commit({ 'crates/one/tests/flat.rs': 'pub fn help() {}\n', 'crates/one/tests/user.rs': 'mod flat;\n#[test]\nfn user() {}\n', 'crates/one/tests/other.rs': '#[path = "flat.rs"]\nmod renamed;\n#[test]\nfn other() {}\n' })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/tests/flat.rs': 'pub fn help() -> u32 { 1 }\n' })
    expect(Object.keys(select('pr').chosen)).toEqual(['crates/one/tests/other.rs', 'crates/one/tests/user.rs'])
    commit({ 'crates/one/tests/flat.rs': '#[test]\nfn own() {}\n' })
    expect(Object.keys(select('pr').chosen).sort()).toEqual(['crates/one/tests/flat.rs', 'crates/one/tests/other.rs', 'crates/one/tests/user.rs'])
  })

  test('a deleted test file leaves nothing to repeat', () => {
    commit({ 'packages/one/tests/a.test.ts': null, 'crates/one/tests/alone.rs': null })
    expect(select()).toEqual({ chosen: {}, direct: [], unmatched: [], removed: ['crates/one/tests/alone.rs', 'packages/one/tests/a.test.ts'] })
    git('checkout', '-qb', 'next')
    commit({ 'crates/one/tests/whole.rs': 'mod common;\n' })
    expect(select('pr').chosen).toEqual({ 'crates/one/tests/whole.rs': ['crates/one/tests/whole.rs'] })
  })

  test('a renamed file is chosen under its new name', () => {
    git('mv', 'packages/one/tests/a.test.ts', 'packages/one/tests/z.test.ts')
    git('mv', 'crates/one/src/part.rs', 'crates/one/src/piece.rs')
    git('commit', '-qm', 'move')
    expect(select()).toEqual({
      chosen: { 'crates/one/src': ['crates/one/src/part.rs', 'crates/one/src/piece.rs'], 'packages/one/tests/z.test.ts': ['packages/one/tests/z.test.ts'] },
      direct: ['packages/one/tests/z.test.ts'],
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
    expect(selection).toEqual({ chosen: {}, direct: [], unmatched: ['packages/one/tests/unused.ts'], removed: [] })
    expect(foundNothing(selection)).toBe(true)
    commit({ 'crates/one/src/part.rs': 'fn a() {}\n' })
    expect([Object.keys(select().chosen), foundNothing(select())]).toEqual([['crates/one/src'], true])
    commit({ 'packages/one/tests/a.test.ts': tsTest('test(\'a\', () => { void 1 })') })
    expect(foundNothing(select())).toBe(false)
    // Tests inside src count when a helper from elsewhere leads to them.
    git('checkout', '-q', 'main')
    git('checkout', '-qb', 'data')
    commit({ 'crates/one/src/lib.rs': 'const A: &str = include_str!("../testdata/rows.txt");\n', 'crates/one/testdata/rows.txt': '1\n' })
    git('checkout', '-qb', 'data-next')
    commit({ 'crates/one/testdata/rows.txt': '2\n', 'packages/one/tests/unused.ts': 'export const a = 2\n' })
    expect(select('data')).toEqual({ chosen: { 'crates/one/src': ['crates/one/testdata/rows.txt'] }, direct: ['crates/one/src'], unmatched: ['packages/one/tests/unused.ts'], removed: [] })
    expect(foundNothing(select('data'))).toBe(false)
    expect(describeSelection(selection)).toContain('Changed, but no test found that uses it:\n\n```text\npackages/one/tests/unused.ts\n```')
  })
})

const ROOT = resolve(import.meta.dirname, '../..')

test('cargo builds every test program of a src, whatever its path', () => {
  const dir = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
  try {
    const crate = (name: string, manifest: string, files: string[], more = ''): string[] => {
      for (const file of files) {
        mkdirSync(dirname(join(dir, name, file)), { recursive: true })
        writeFileSync(join(dir, name, file), '#[test] fn a() {}\nfn main() {}\n')
      }
      writeFileSync(join(dir, name, 'Cargo.toml'), `[package]\nname = "${name}"\nversion = "0.1.0"\nedition = "2024"\n${more}[workspace]\n[features]\noff = []\n${manifest}`)
      // `crates` names the toolchain.
      const output = execFileSync('cargo', cargoArgs(join(dir, name, 'Cargo.toml'), ['crates/one/src']), { cwd: join(ROOT, 'crates'), encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
      return programsIn(output, join(dir, name)).filter(({ source }) => source.startsWith('src/')).map(({ source, what }) => `${what}: ${source}`).sort()
    }
    expect(crate('usual', '', ['src/lib.rs', 'src/main.rs', 'src/bin/more/main.rs', 'tests/a.rs'])).toEqual(['bin more: src/bin/more/main.rs', 'bin usual: src/main.rs', 'lib usual: src/lib.rs'])
    expect(crate('off', '[lib]\ntest = false\n[[bin]]\nname = "off"\npath = "src/main.rs"\ntest = false\n', ['src/lib.rs', 'src/main.rs'])).toEqual(['bin off: src/main.rs', 'lib off: src/lib.rs'])
    const own = (kind: string, name: string, more = ''): string => `[[${kind}]]\nname = "${name}"\npath = "src/${name}/main.rs"\n${more}\n`
    expect(crate('own', `[lib]\npath = "src/engine.rs"\n${own('bin', 'x')}${own('test', 'y')}${own('example', 'z', 'test = true')}${own('bin', 'needs', 'required-features = ["off"]')}`, ['src/engine.rs', 'src/x/main.rs', 'src/y/main.rs', 'src/z/main.rs', 'src/needs/main.rs']))
      .toEqual(['bin x: src/x/main.rs', 'example z: src/z/main.rs', 'lib own: src/engine.rs', 'test y: src/y/main.rs'])
    expect(crate('noauto', '[lib]\npath = "src/engine.rs"\ntest = false\n', ['src/engine.rs', 'src/main.rs'])).toEqual(['bin noauto: src/main.rs', 'lib noauto: src/engine.rs'])
    expect(crate('program', '', ['src/lib.rs', 'src/main.rs'], 'autolib = false\n')).toEqual(['bin program: src/main.rs'])
    expect(crate('native', '[lib]\ncrate-type = ["cdylib"]\ntest = false\n', ['src/lib.rs'])).toEqual(['cdylib native: src/lib.rs'])
    expect(crate('macros', '[lib]\nproc-macro = true\ntest = false\n', ['src/lib.rs'])).toEqual(['proc-macro macros: src/lib.rs'])
    expect(crate('none', '[lib]\npath = "engine/lib.rs"\n', ['engine/lib.rs', 'src/data.txt'])).toEqual([])
  } finally {
    rmSync(dir, { recursive: true })
  }
}, 60_000)

test('a crate without a library is not asked for one, also beside others that have one', () => {
  const flags = (crate: string): string[] => cargoArgs(join(ROOT, crate, 'Cargo.toml'), [`${crate}/src`]).slice(5)
  expect(flags('crates/server')).toEqual(['--tests', '--bins'])
  expect(flags('crates/core')).toEqual(['--tests', '--bins', '--lib'])
})

function rounds(unit: string, failedIn: number[] = [], count = 20): Result[] {
  return Array.from({ length: count }, (_, i) => ({ unit, round: i + 1, code: 0, seconds: 1, failed: failedIn.includes(i + 1) ? ['t'] : [], ran: { [unit]: ['a', 'b'] } }))
}
const selectionOf = (...targets: string[]): Selection => ({ chosen: Object.fromEntries(targets.map((t) => [t, [t]])), direct: targets, unmatched: [], removed: [] })
const firstOf = (results: Result[], more: Partial<First> = {}): First => ({ started: 0, selection: selectionOf('u'), units: { u: ['u'] }, parts: [], results, slowness: [], ...more })
const verdict = (results: Result[], more?: Partial<First>): Verdict => judge(firstOf(results, more), [], ['success', 'skipped'])
// A Rust test has nothing but its name.
const placesOf = (...tests: string[]): Record<string, string> => Object.fromEntries(tests.map((test) => [test, test]))
const partOf = (results: Result[], broken?: string): Part => ({ started: 0, results, slowness: [], ...broken === undefined ? {} : { broken } })

// The path to a result file only works on Linux, where the job runs.
describe.skipIf(!existsSync('/proc/self/task'))('real programs', () => {
  let dir: string
  let turn = 0
  const runOf = async (unit: Unit, round: number, env: Record<string, string> = {}): Promise<Result> => {
    const path = join(dir, `turn-${++turn}.result`)
    const { command, args, cwd, env: own } = withResult(unit, path)
    const [status] = await once(spawn(command, args, { cwd, env: { ...process.env, ...own, ...env }, stdio: 'ignore' }), 'exit') as [number | null]
    return resultOf(unit.name, round, { code: status, seconds: 1 }, () => existsSync(path) ? unit.read(readFileSync(path, 'utf8')) : { failed: [] })
  }
  // The verdict on 20 rounds of a program, here with another one beside it that is fine.
  const verdictOn = (unit: Unit, results: Result[]): Verdict =>
    verdict([...results, ...rounds('v')], { selection: selectionOf(...unit.targets, 'v'), units: { [unit.name]: unit.targets, v: ['v'] } })

  describe('Rust', () => {
    let program: string
    beforeAll(() => {
      dir = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
      program = join(dir, 'planted')
      writeFileSync(`${program}.rs`, `
fn mode(name: &str) -> bool { std::env::var("PLANTED").is_ok_and(|m| m.split(' ').any(|m| m == name)) }
#[test] fn a_first() {
    if mode("summary") { std::process::Command::new("echo").arg("\\ntest result: ok. 5 passed; 0 failed; 0 ignored;").status().unwrap(); }
    if mode("lines") { println!("ok d_last\\nfailed a_first"); eprintln!("test d_last ... FAILED"); }
}
#[test] fn b_second() { assert!(!mode("fail")); }
#[test] #[ignore = "a reason, with b_second"] fn c_ignored() {}
#[test] #[should_panic(expected = "yes")] fn c_panics() { panic!("yes") }
#[test] fn c_starts_itself() {
    if mode("again") && std::env::var("CHILD").is_err() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        std::process::exit(child.args(std::env::args().skip(1)).env("CHILD", "1").status().unwrap().code().unwrap());
    }
}
#[test] fn d_last() {
    if mode("exit") { std::process::exit(0) }
    if mode("killed") { std::process::Command::new("kill").args(["-9", &std::process::id().to_string()]).status().unwrap(); }
}
`)
      // `crates` names the toolchain.
      execFileSync('rustc', ['--edition=2024', '--test', '-o', program, `${program}.rs`], { cwd: join(ROOT, 'crates') })
    }, 120_000)
    afterAll(() => rmSync(dir, { recursive: true }))
    const unit = (): Unit => rustUnit('r', 'crates/r/src', dir, program, (...args) => execFileSync(program, args, { encoding: 'utf8' }))
    const twenty = async (env: (round: number) => string): Promise<Verdict> => {
      const own = unit()
      const results: Result[] = []
      for (let round = 1; round <= 20; round++)
        results.push(await runOf(own, round, { PLANTED: env(round), RUST_TEST_THREADS: round % 2 ? '4' : '1' }))
      return verdictOn(own, results)
    }

    test('that are fine are green, whatever they print', async () => {
      expect(await runOf(unit(), 1)).toEqual({ unit: 'r', round: 1, code: 0, seconds: 1, failed: [], ran: { 'crates/r/src': ['a_first', 'b_second', 'c_panics', 'c_starts_itself', 'd_last'] }, failedTests: 0, places: { 'crates/r/src': placesOf('a_first', 'b_second', 'c_panics', 'c_starts_itself', 'd_last') } })
      expect(await twenty(() => 'lines summary')).toMatchObject({ red: false, reasons: ['no failure in 20 rounds'] })
    })
    test.each([
      ['a failure', 'fail', 'r > b_second'],
      ['a failure, the summary of another program and an early end', 'summary fail exit', 'r > '],
      ['the summary of another program and an early end', 'summary exit', 'r: ended with exit code 0 and without a complete result'],
      ['an early end', 'exit', 'r: ended with exit code 0 and without a complete result'],
      ['a signal', 'killed', 'r: ended with '],
      ['a copy of itself with the same arguments that passes', 'again', 'r: ended with '],
    ])('are red with %s, in every round and in one', async (_, mode, name) => {
      for (const env of [() => mode, (round: number) => round === 13 ? mode : '']) {
        const { red, text } = await twenty(env)
        expect(red).toBe(true)
        // Several tests run at once, so an early end can come before the failure.
        expect(text).toContain(mode.includes('fail exit') ? 'r' : name)
      }
    })
    test('that do not list their tests cannot be built', () => {
      expect(() => rustUnit('r', 'r', dir, 'true', () => 'Benchmarking\n')).toThrow('r does not list its tests: Benchmarking')
    })
  })

  describe('Vitest', () => {
    let file: string
    // Below `scripts/tests`, so that Vitest finds it like any other.
    beforeEach(() => {
      dir = mkdtempSync(join(ROOT, 'scripts/tests/repeat-test-'))
      file = join(dir, 'a.test.ts').slice(ROOT.length + 1)
    })
    afterEach(() => rmSync(dir, { recursive: true }))
    const write = (body: string, path = file): void =>
      writeFileSync(join(ROOT, path), `import { readFileSync } from 'node:fs'\nimport { spawnSync } from 'node:child_process'\nimport process from 'node:process'\nimport { afterAll, afterEach, aroundEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'\n${body}`)
    const unit = (...more: string[]): Unit => {
      const own = vitestUnit('.', [file])
      return { ...own, args: [...own.args, ...more] }
    }
    // Real runs with the mode off and on, and the verdicts on 20 rounds with one such round and with only such rounds.
    const both = async (more: string[] = []): Promise<{ off: Result, on: Result, one: Verdict, all: Verdict }> => {
      const own = unit(...more)
      const [off, on] = await Promise.all([runOf(own, 1), runOf(own, 2, { PLANTED: 'on' })])
      const all = (pick: (round: number) => Result): Verdict => verdictOn(own, Array.from({ length: 20 }, (_, i) => ({ ...pick(i + 1), round: i + 1 })))
      return { off, on, one: all((round) => round === 13 ? on : off), all: all(() => on) }
    }
    const ON = 'const on = process.env.PLANTED === \'on\'\n'
    const FINE = 'test(\'fine\', () => {})\n'

    test.each([
      ['a test', 'test(\'x\', () => { expect(on).toBe(false) })', [' > x']],
      ['a suite before its tests', 'describe(\'d\', () => {\n  beforeAll(() => { if (on) throw new Error(\'early\') })\n  test(\'x\', () => {})\n})', [' > d: an error in the suite, outside of its tests']],
      ['a suite after its tests', 'describe(\'d\', () => {\n  afterAll(() => { if (on) throw new Error(\'late\') })\n  test(\'x\', () => {})\n})', [' > d: an error in the suite, outside of its tests']],
      ['a file after its tests, with the text for a file without a test', 'afterAll(() => { if (on) throw new Error(\'No test suite found for x\') })', [': the file itself']],
      ['a file while it loads, with the very text for a file without a test', 'if (on) throw new Error(\'No test suite found in file \' + import.meta.filename)', [': Vitest found no test in it', ': the file itself']],
      ['nothing in particular', 'test(\'x\', () => { if (on) void Promise.reject(new Error(\'loose\')) })', ['an error outside of its tests']],
      ['a test that passes when it is tried again', 'let n = 0\ntest(\'x\', { retry: 1 }, () => { if (on) expect(n++).toBe(1) })', [' > x: it failed in a try that does not count']],
      ['a test that leaves itself out when it is tried again', 'let n = 0\ntest(\'x\', { retry: 1 }, ({ skip }) => { if (n++) skip(); if (on) expect(1).toBe(2) })', [' > x: it failed in a try that does not count']],
      ['a test that leaves itself out when it is repeated', 'let n = 0\ntest(\'x\', { repeats: 1, retry: { count: 1, condition: /never/ } }, ({ skip }) => { if (n++) skip(); if (on) expect(1).toBe(2) })', [' > x: it failed in a try that does not count']],
      ['a test that then leaves itself out', 'test(\'x\', ({ skip }) => { if (on) expect.soft(1).toBe(2); skip() })', [' > x: it failed in a try that does not count']],
      ['a test in a suite that then leaves itself out', 'describe(\'d\', () => { test(\'x\', ({ skip }) => { if (on) expect.soft(1).toBe(2); skip() }) })', [' > d > x: it failed in a try that does not count']],
      ['a test that a hook then leaves out', 'afterEach(({ skip }) => skip())\ntest(\'x\', () => { if (on) expect(1).toBe(2) })', [' > x: it failed in a try that does not count']],
      ['a hook after a test that left itself out', 'afterEach(({ task }) => { if (on && task.name === \'x\') throw new Error(\'late\') })\ntest(\'x\', ({ skip }) => skip())', [' > x: it failed in a try that does not count']],
      ['a fixture after a test that left itself out', 'const own = test.extend<{ thing: string }>({ thing: async ({}, use) => { await use(\'a\'); if (on) throw new Error(\'late\') } })\nown(\'x\', ({ skip, thing }) => skip(thing))', [' > x: it failed in a try that does not count']],
      ['a fixture of the whole worker, at its end', 'const own = test.extend<object, { thing: string }>({ thing: [async ({}, use) => { await use(\'a\'); if (on) throw new Error(\'late\') }, { scope: \'worker\' }] })\nown(\'x\', ({ thing }) => { expect(thing).toBe(\'a\') })', ['an error outside of its tests']],
      ['a fixture of the whole worker that throws nothing', 'const own = test.extend<object, { thing: string }>({ thing: [async ({}, use) => { await use(\'a\'); if (on) throw null }, { scope: \'worker\' }] })\nown(\'x\', ({ thing }) => { expect(thing).toBe(\'a\') })', ['an error outside of its tests']],
      ['a test that should fail and does not', 'if (on) test.fails(\'x\', { retry: 1 }, () => {})', [' > x']],
      ['a hook around a test that leaves itself out when it is tried again', 'let n = 0\naroundEach(async (run, { skip, task }) => { if (!on || task.name !== \'x\') return run(); if (n++) skip(); throw new Error(\'early\') })\ntest(\'x\', { retry: 1 }, () => {})', [' > x: it failed in a try that does not count']],
      ['a hook around a test that leaves itself out', 'aroundEach(async (run, { skip, task }) => { if (!on || task.name !== \'x\') return run(); try { skip() } finally { throw new Error(\'late\') } })\ntest(\'x\', () => {})', [' > x: it failed in a try that does not count']],
      ['a file that asks for hooks at the same time', 'if (on) vi.setConfig({ sequence: { hooks: \'parallel\' } })\nbeforeEach(({ skip }) => skip())\nbeforeEach(() => { if (on) expect(1).toBe(2) })\ntest(\'x\', () => {})', [': Vitest found no test in it', ': the file itself']],
      ['a hook of a file that changes that setting later', 'const sequence: { hooks: \'stack\' | \'parallel\' } = { hooks: \'stack\' }\nvi.setConfig({ sequence })\nsequence.hooks = \'parallel\'\ndescribe(\'d\', () => {\n  beforeEach(async () => { await new Promise((resolve) => setTimeout(resolve, 50)); if (on) expect(1).toBe(2) })\n  beforeEach(({ skip }) => skip())\n  test(\'x\', () => {})\n})', [' > d > x']],
      ['a hook that asks for hooks at the same time', 'beforeEach(() => { if (on) vi.setConfig({ sequence: { hooks: \'parallel\' } }) })', [' > fine']],
      // Vitest marks this one as failed before it marks it as skipped, so it looks the same as the one above.
      ['a hook around a test, where a skip counts as one,', 'aroundEach(async (run, { skip, task }) => { if (!on || task.name !== \'x\') return run(); skip() })\ntest(\'x\', () => {})', [' > x: it failed in a try that does not count']],
      ['a test without a message before a hook leaves it out', 'afterEach(({ skip }) => skip())\ntest(\'x\', async () => { if (on) await Promise.any([]) })', [' > x: it failed in a try that does not count']],
      ['the preparation of a test that should fail', 'if (on) describe(\'d\', () => { beforeEach(() => { throw new Error(\'early\') }); test.fails(\'x\', () => {}) })', [' > d > x: it should fail, but Vitest does not say whether it did so for the right reason']],
      ['the clean-up of a test that should fail', 'if (on) describe(\'d\', () => { afterEach(() => { throw new Error(\'late\') }); test.fails(\'x\', () => { throw new Error(\'expected\') }) })', [' > d > x: it should fail, but Vitest does not say whether it did so for the right reason']],
    ])('an error in %s is red', async (_, body, names) => {
      write(`${ON}${FINE}${body}`)
      const { off, on, one, all } = await both()
      expect(off).toMatchObject({ code: 0, failed: [] })
      expect(on.code).toBe(1)
      expect(on.failed.map((f) => f.replace(`${file}: an`, 'an')).sort()).toEqual(names.map((n) => n.startsWith('an ') ? n : `${file}${n}`).sort())
      expect([one.red, all.red]).toEqual([true, true])
    }, 60_000)

    // What a new version of Vitest could do: not call the runner, not all of it, or keep the result somewhere else.
    test.each([
      ['is not there', 'TestRunner', ': `repeat-runner.ts` did not check it'],
      ['is not told that a file begins', 'class extends RepeatRunner { onBeforeRunSuite() {} }', ': `repeat-runner.ts` did not check it'],
      ['is not told that a file ends', 'class extends RepeatRunner { onAfterRunSuite() {} }', ': `repeat-runner.ts` did not check it'],
      ['does not see the result', 'class extends RepeatRunner {\n  async onBeforeRunSuite(file) { await super.onBeforeRunSuite(file); for (const test of file.tasks) Object.defineProperty(test, \'result\', { value: undefined, writable: true, enumerable: true }) }\n}', ' > x: nobody watched how it ended'],
      ['sees a failed result that is replaced as a whole', 'class extends RepeatRunner {\n  onBeforeTryTask(test) { test.result = { ...test.result, state: \'fail\' }; test.result = { ...test.result, state: \'run\' } }\n}', ' > x: it failed in a try that does not count'],
    ])('it is red when the runner %s', async (_, runner, name) => {
      // One that only leaves itself out would else look like one that never ran.
      write(`${ON}test('x', ({ skip }) => skip())`)
      writeFileSync(join(dir, 'runner.mjs'), `import { TestRunner } from 'vitest'\nimport RepeatRunner from '${ROOT}/scripts/repeat-runner.ts'\nexport default ${runner}\nvoid [TestRunner, RepeatRunner]\n`)
      writeFileSync(join(dir, 'reporter.mjs'), `export default class {\n  onInit(vitest) { for (const { config } of vitest.projects) config.runner = '${dir}/runner.mjs' }\n}\n`)
      const { on, all } = await both([`--reporter=${dir}/reporter.mjs`])
      expect(on.failed.join('\n')).toContain(name)
      expect(all.red).toBe(true)
    }, 60_000)

    // No process fails here, but the rounds are not the same.
    test.each([
      ['a test that skips itself', 'test(\'x\', ({ skip }) => { if (on) skip() })'],
      ['a test that is not always there', 'if (on) test(\'x\', () => {})'],
      ['tests whose titles read the same when they are joined', 'const x = (title: string) => test(title, () => {})\nif (on) describe(\'p\', () => x(\'q > 0\'))\nelse describe(\'p > q\', () => x(\'0\'))'],
      ['two tests with one title at the same place of which only one is there', 'if (on) test(\'x\', () => {})\nelse test(\'x\', () => {})'],
      ['tests with one title that take turns', 'for (const skip of [on, !on]) test.skipIf(skip)(\'x\', () => {})'],
    ])('%s is red when it changes between the rounds', async (_, body) => {
      write(`${ON}${FINE}${body}`)
      const { off, on, one } = await both()
      expect([off.failed, on.failed]).toEqual([[], []])
      expect(one).toMatchObject({ red: true, reasons: ['not the same tests in every round'] })
    }, 60_000)

    test('projects that take turns with a test are red', async () => {
      write('test.skipIf(process.env.PROJECT !== (process.env.PLANTED ?? \'off\'))(\'x\', () => {})')
      const project = (name: string): string => `{ root: '${ROOT}', test: { name: '${name}', env: { PROJECT: '${name}' }, include: ['${file}'] } }`
      writeFileSync(join(dir, 'vitest.config.ts'), `export default { root: '${ROOT}', test: { projects: [${project('on')}, ${project('off')}] } }\n`)
      const { off, on, one } = await both([`--config=${dir}/vitest.config.ts`])
      expect([off.failed, on.failed]).toEqual([[], []])
      expect(one).toMatchObject({ red: true, reasons: ['not the same tests in every round'] })
    }, 60_000)

    test.each([
      ['a file without a test', '', '{}', ': Vitest found no test in it'],
      ['an empty suite', 'describe(\'d\', () => {})', '{}', ': Vitest found no test in it'],
      ['a file that the configuration leaves out', FINE, '{ exclude: [\'**/a.test.ts\'] }', ': Vitest found no test in it'],
      ['a configuration with hooks that run at the same time', FINE, '{ sequence: { hooks: \'parallel\' } }', ''],
      ['a configuration with a runner of its own', FINE, '{ runner: \'vitest/runners\' }', ''],
      ['a setup of all files that throws', FINE, '{ globalSetup: [\'./setup.ts\'] }', ''],
      ['a clean-up of all files that throws', FINE, '{ globalSetup: [\'./teardown.ts\'] }', ': an error outside of its tests'],
      ['a clean-up of all files that ends the program', FINE, '{ globalSetup: [\'./exit.ts\'] }', ''],
      ['a clean-up of all files that never ends', FINE, '{ globalSetup: [\'./never.ts\'] }', ''],
      ['a setup of all files that leaves a timer', FINE, '{ globalSetup: [\'./timer.ts\'], teardownTimeout: 500 }', ': Vitest did not end by itself'],
      ['a setup of all files that ends the program after Vitest closed', FINE, '{ globalSetup: [\'./late-exit.ts\'] }', ''],
      ['a setup of all files that starts a timer when all is done', FINE, '{ globalSetup: [\'./late-timer.ts\'], teardownTimeout: 500 }', ': Vitest did not end by itself'],
      ['a configuration that drops errors', FINE, '{ onUnhandledError: () => false }', ''],
      // The larger file runs first, so that Vitest gives up on its worker while the other one still runs.
      ['a worker that does not stop in time', `// ${'-'.repeat(2000)}\nconst own = test.extend<object, { thing: string }>({ thing: [async ({}, use) => { await use('a'); await new Promise((resolve) => setTimeout(resolve, 400)) }, { scope: 'worker' }] })\nown('x', ({ thing }) => { expect(thing).toBe('a') })`, '{ teardownTimeout: 100 }', ': an error outside of its tests'],
    ])('%s is red', async (_, body, config, name) => {
      write(body)
      writeFileSync(join(dir, 'setup.ts'), 'export default () => { throw new Error(\'planted\') }\n')
      // Vitest takes every path that contains the one it is given.
      write('test(\'other\', () => new Promise((resolve) => setTimeout(resolve, 700)))', `${file}x`)
      writeFileSync(join(dir, 'exit.ts'), 'import process from \'node:process\'\nexport default () => () => process.exit(0)\n')
      writeFileSync(join(dir, 'timer.ts'), 'export default () => { setInterval(() => {}, 60_000) }\n')
      writeFileSync(join(dir, 'late-exit.ts'), 'import process from \'node:process\'\nexport default () => { setTimeout(() => process.exit(0), 5000) }\n')
      writeFileSync(join(dir, 'late-timer.ts'), 'import process from \'node:process\'\nexport default () => { process.once(\'beforeExit\', () => { setInterval(() => {}, 60_000) }) }\n')
      writeFileSync(join(dir, 'never.ts'), 'export default () => () => new Promise(() => {})\n')
      writeFileSync(join(dir, 'teardown.ts'), 'export default () => () => { throw new Error(\'planted\') }\n')
      writeFileSync(join(dir, 'vitest.config.ts'), `export default { root: '${ROOT}', test: ${config.replace('./', `${dir}/`)} }\n`)
      const { on, all } = await both([`--config=${dir}/vitest.config.ts`])
      expect(on.failed.join('\n')).toContain(`${file}${name}`)
      if (name.startsWith(': an error'))
        expect(on.code).toBe(1)
      expect(all.red).toBe(true)
    }, 60_000)

    test('a file whose tests are all skipped before it runs is not red', async () => {
      write('describe.skip(\'a\', () => { describe.skip(\'b\', () => { describe(\'c\', () => { test(\'x\', () => {}) }) }) })\ndescribe.todo(\'d\', () => { test(\'y\', () => {}) })\ntest.todo(\'z\')')
      const { on } = await both()
      expect(on).toMatchObject({ code: 0, failed: [], ran: { [file]: [] } })
      write(`${FINE}describe.skip('a', () => { describe.skip('b', () => { describe('c', () => { test('x', () => {}) }) }) })`)
      expect((await both()).on).toMatchObject({ code: 0, failed: [] })
    }, 60_000)

    test('tests of a file that nobody chose do not count, but their failures do', async () => {
      write(`${ON}test.skip('x', () => {})`)
      // Vitest takes every path that contains the one it is given.
      write(`${ON}test('other', () => { expect(on).toBe(false) })`, `${file}x`)
      const { off, on } = await both()
      expect(off).toMatchObject({ code: 0, failed: [], ran: { [file]: [] } })
      expect(on.failed).toEqual([`${file}x > other`])
      expect(verdict(Array.from({ length: 20 }, (_, i) => ({ ...off, round: i + 1 })), { selection: selectionOf(file), units: { [file]: [file] } })).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
    }, 60_000)

    test('a Vitest that a test or the configuration starts cannot write the result', async () => {
      write(`${ON}test('x', () => {
  expect(process.env.REPEAT_RESULT).toBeUndefined()
  if (on) process.exitCode = spawnSync(process.execPath, process.argv.slice(1)).status
})`)
      expect((await both()).off).toMatchObject({ code: 0, failed: [] })
      // It starts itself again before there is a reporter, and ends as that one does.
      writeFileSync(join(dir, 'vitest.config.ts'), `import { spawnSync } from 'node:child_process'
if (process.env.PLANTED === 'on' && !process.env.CHILD)
  process.exit(spawnSync(process.execPath, process.argv.slice(1), { env: { ...process.env, CHILD: '1' } }).status)
export default { root: '${ROOT}' }
`)
      write(FINE)
      const { off, on, all } = await both([`--config=${dir}/vitest.config.ts`])
      expect(off).toMatchObject({ code: 0, failed: [] })
      expect(on.ran).toBeUndefined()
      expect(all.red).toBe(true)
    }, 60_000)

    test('skipped, open, repeated and shuffled tests that stay the same are green', async () => {
      write('test(\'a\', () => {})\ntest(\'a\', () => {})\ntest.skip(\'s\', () => {})\ntest.todo(\'t\')\ntest(\'r\', { repeats: 1 }, () => {})\ntest(\'k\', ({ skip }) => skip())\ntest.each([1, 2])(\'e%i\', () => {})\ndescribe(\'d\', () => { test(\'a\', () => {}) })')
      const { off, on, one } = await both(['--sequence.shuffle'])
      expect(Object.values(off.ran!).flat()).toHaveLength(6)
      expect([off.failed, on.failed, one.reasons]).toEqual([[], [], ['no failure in 20 rounds']])
      write('test.skip(\'s\', () => {})')
      expect((await both()).all).toMatchObject({ red: false, reasons: ['no failure in 20 rounds, but 1 ran no test'] })
    }, 60_000)

    test('what failed is known when it is stopped while another test still runs', async () => {
      // Vitest can hold back what happened until something else happens at least 100 ms later.
      write(`test('old', () => { expect(1).toBe(2) })
test.fails('should fail', () => {})
const pause = () => new Promise((done) => setTimeout(done, 300))
test('pause', pause)
test('slow', { timeout: 60_000 }, async () => { await pause(); return new Promise(() => {}) })`)
      const path = join(dir, 'result')
      const { command, args, cwd } = withResult(unit(), path)
      const child = spawn(command, args, { cwd, stdio: 'ignore' })
      const told = (): Told => unit().read(existsSync(path) ? readFileSync(path, 'utf8') : '')
      try {
        await vi.waitFor(() => expect(told()).toEqual({ failed: [`${file} > old`, `${file} > should fail`] }), 50_000)
      } finally {
        child.kill('SIGKILL')
        await once(child, 'exit')
      }
      expect(resultOf(file, 1, { code: null, seconds: 1, stopped: 'job' }, told)).toEqual({ unit: file, round: 1, code: null, seconds: 1, stopped: 'job', failed: [`${file} > old`, `${file} > should fail`] })
    }, 60_000)
  })
})

describe('a result', () => {
  const rust = (text: string): Told => readRustResult(text, 'u', 'crates/u/src', ['m::a', 'm::b', 'c'], ['c'])
  const end = (more: object = {}, tests: object[] = [{ titles: ['x'], place: '2:1', state: 'passed' }]): string => `${JSON.stringify({ reason: 'passed', files: [{ file: '/r/a.test.ts', project: '', tests }], ...more })}\n`
  const vitest = (text: string): Told => readVitestResult(text, 'u', '/r', ['a.test.ts'])

  test('of Rust is only complete with one right line for each test', () => {
    expect(rust('ignored: why m::a, c\nok m::b\nok m::a\n')).toEqual({ failed: [], open: [], ran: { 'crates/u/src': ['m::a', 'm::b'] }, failedTests: 0, places: { 'crates/u/src': placesOf('m::a', 'm::b') } })
    expect(rust('ignored c\nfailed m::b\nok m::a\n')).toMatchObject({ failed: ['u > m::b'], ran: { 'crates/u/src': ['m::a'] }, failedTests: 1, places: { 'crates/u/src': placesOf('m::a', 'm::b') } })
    for (const text of ['', 'ok m::a\nok m::b\n', 'ok m::a\nok m::b\nignored c', 'ok m::a\nok m::b\nok c\n', 'ok m::a\nok m::a\nok m::b\nignored c\n', 'ok m::a\nok m::b\nignored c\nok d\n', 'ok m::a\nignored m::b\nignored c\n', 'ok m::a\nfine m::b\nignored c\n', 'ok m::a\nok  m::b\nignored c\n', 'ok m::a\nok m::b\nignored c\n\n', 'ok m::a\nok m::b\nignored c\nok', 'ignored: one\nok m::a\nok m::b\nok c\n', 'ok m::a\nok m::b\nignoredly c\n'])
      expect([text, rust(text).ran]).toEqual([text, undefined])
    expect(rust('ok m::a\nfailed m::b')).toMatchObject({ failed: [], open: ['m::b', 'c'] })
  })

  test('of Vitest is only complete with its last line at the end', () => {
    expect(vitest(end())).toEqual({ failed: [], ran: { 'a.test.ts': ['x (2:1) ["",1,["x"]]'] }, failedTests: 0, places: { 'a.test.ts': { 'x (2:1) ["",1,["x"]]': '["","2:1",["x"]]' } } })
    // One that never ended counts too, and each of two with one title.
    expect(vitest(end({}, ['passed', 'failed', 'failed', 'pending', 'skipped'].map((state) => ({ titles: ['x'], place: '2:1', state }))))).toMatchObject({ failed: ['a.test.ts > x'], failedTests: 3, places: { 'a.test.ts': Object.fromEntries([1, 2, 3, 4].map((position) => [`x (2:1) ["",${position},["x"]]`, '["","2:1",["x"]]'])) } })
    expect(vitest(`["/r/a.test.ts"," > x"]\n["/r/a.test.ts"," > x"]\n["",": loose"]\n${end()}`).failed).toEqual(['a.test.ts > x', 'u: loose'])
    for (const text of ['', end().trimEnd(), `${end()}["","late"]\n`, `${end()}x`, `{}\n${end()}`, end() + end(), '["/r/a.test.ts"," > x"]\n'])
      expect([text, vitest(text).ran]).toEqual([text, undefined])
    for (const text of ['x\n', '{}\n', 'null\n'])
      expect(resultOf('u', 1, { code: 0, seconds: 1 }, () => vitest(text)).failed).not.toEqual([])
    expect(vitest(end({ reason: 'interrupted' })).failed).toEqual(['u: Vitest ended as interrupted'])
    expect(vitest(end({}, [{ titles: ['d', 'x'], place: '2:1', state: 'pending' }])).failed).toEqual(['a.test.ts > d > x'])
    expect(vitest(end({ files: [] })).failed).toEqual(['a.test.ts: Vitest found no test in it'])
  })

  // Every way a process can end, with everything its file can say.
  const files: [string, () => Told, boolean][] = [
    ['a complete file of Rust', () => rust('ok m::a\nok m::b\nignored c\n'), true],
    ['a complete file of Vitest', () => vitest(end()), true],
    ['a failure of Rust', () => rust('failed m::a\nok m::b\nignored c\n'), false],
    ['a failure of Vitest', () => vitest(`["/r/a.test.ts"," > x"]\n${end()}`), false],
    ['a cut file of Rust', () => rust('ok m::a\nok m'), false],
    ['a cut file of Vitest', () => vitest(end().slice(0, -5)), false],
    ['an empty file of Rust', () => rust(''), false],
    ['an empty file of Vitest', () => vitest(''), false],
    ['no file', () => ({ failed: [] }), false],
    ['a file that cannot be read', () => ({ failed: [], ran: { u: [readFileSync('/gone', 'utf8')] } }), false],
    ['the file of the other kind', () => vitest('ok m::a\nok m::b\nignored c\n'), false],
    ['the file of another program', () => rust('ok other\n'), false],
    ['more than it may say', () => ({ failed: [], ran: { u: ['a', 'b'] }, code: 0, unit: 'v', round: 1 }), true],
  ]
  const ends = [0, 1, 2, 101, 127, 134, 137, 139, null].flatMap((code) => ([undefined, 'job', 'limit'] as const).map((stopped) => ({ code, seconds: 1, ...stopped ? { stopped } : {} })))
  test.each(files)('is good only after exit code 0 and with a complete file: %s', (_, read, fine) => {
    const other = resultOf('u', 7, { code: 0, seconds: 1 }, read)
    for (const ended of ends) {
      const good = fine && ended.code === 0 && !('stopped' in ended)
      const result = resultOf('u', 7, ended, read)
      expect([ended, result.failed.length > 0 || 'stopped' in ended]).toEqual([ended, !good])
      expect([ended, verdict(rounds('u').map((r) => ({ ...result, round: r.round }))).red]).toEqual([ended, !good])
      expect([ended, verdict(rounds('u').map((r) => r.round === 7 ? result : { ...r, ran: other.ran ?? r.ran! })).red]).toEqual([ended, !good])
      // A good result for the same round does not help.
      expect(verdict([...rounds('u').map((r) => ({ ...r, ran: other.ran ?? r.ran! })), result]).red).toBe(true)
    }
  })

  test('names how the process ended', () => {
    const failed = (ended: Partial<Result>, told: Told = { failed: [], ran: {} }): string[] => resultOf('u', 3, { code: 0, seconds: 90, ...ended }, () => ({ ...told, failed: [...told.failed] })).failed
    expect(failed({})).toEqual([])
    expect(failed({ code: 139 })).toEqual(['u: ended with signal 11'])
    expect(failed({ code: null })).toEqual(['u: ended with a signal'])
    expect(failed({ code: 1 })).toEqual(['u: ended with exit code 1'])
    expect(failed({ code: 1 }, { failed: ['t'] })).toEqual(['t'])
    expect(failed({}, { failed: [] })).toEqual(['u: ended with exit code 0 and without a complete result'])
    expect(failed({ stopped: 'limit' }, { failed: ['t'], open: ['a', 'b', 'c', 'd'] })).toEqual(['t', 'u: stopped after 1.5 minutes, 4 tests had not ended, such as a, b, c'])
    // When the time of the job is up, a test that still runs did nothing wrong.
    expect(failed({ code: null, stopped: 'job' }, { failed: ['t'], open: ['a'] })).toEqual(['t'])
  })

  test('a limit follows the first normal round that ended', () => {
    const [round] = rounds('u', [], 1)
    const took = (n: number, seconds: number, other: Partial<Result> = {}): Result => ({ ...round!, round: n, seconds, ...other })
    expect([limitFor([], false), limitFor([took(1, 10)], true), limitFor([took(1, 10)], false)]).toEqual([600, 480, 180])
    expect([limitFor([took(1, 100)], true), limitFor([took(1, 100), took(2, 230)], false)]).toEqual([1500, 500])
    expect([limitFor([took(1, 600, { stopped: 'limit' })], true), limitFor([took(1, 9, { stopped: 'job' }), took(2, 90)], false)]).toEqual([Infinity, 600])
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

describe('turns and parts', () => {
  test('what was stopped has no second turn, and a program that passed its limit has none left', () => {
    const cut: Result = { ...rounds('u', [], 1)[0]!, round: 19, stopped: 'job' }
    const hung: Result = { ...rounds('v', [], 1)[0]!, round: 4, stopped: 'limit' }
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
  const planned = { parts: [[{ unit: 'u', round: 19 }], [{ unit: 'u', round: 20 }]] }
  const last = rounds('u', [], 1)[0]!

  test('all done is green', () => {
    expect(verdict(rounds('u'))).toMatchObject({ red: false, reasons: ['no failure in 20 rounds'] })
    const [one, two] = [19, 20].map((round) => partOf([{ ...last, round }]))
    expect(judge(firstOf(rounds('u', [], 18), planned), [one, two], ['success', 'success'])).toMatchObject({ red: false, reasons: ['no failure in 20 rounds'] })
  })

  test('no tests is green and says so', () => {
    expect(verdict([], { selection: selectionOf(), units: {} })).toMatchObject({ red: false, reasons: ['no new or changed tests found'] })
  })

  test('a result that is not good is red also when nothing names a reason', () => {
    const one = (more: Partial<Result>): Result[] => rounds('u').map((r) => r.round === 20 ? { ...r, ...more } : r)
    const { ran: _, ...without } = last
    for (const results of [one({ code: 1 }), one({ code: null }), [...rounds('u', [], 19), { ...without, round: 20 }], [...rounds('u'), last]])
      expect(verdict(results)).toMatchObject({ red: true, reasons: ['broken: not every program ended every round well'] })
    expect(verdict(rounds('u'), { selection: selectionOf('u', 'w') })).toMatchObject({ red: true, reasons: ['broken: not every program ended every round well'] })
  })

  test('time up is red and names what did not get its turn', () => {
    const cut: Result = { unit: 'u', round: 18, code: null, seconds: 1, stopped: 'job', failed: [] }
    const { red, reasons, text } = verdict([...rounds('u', [], 17), cut, ...rounds('w', [], 19)], { units: { u: ['u'], v: [], w: [] } })
    expect([red, reasons]).toEqual([true, ['incomplete: 0 of 20 rounds']])
    expect(text).toContain('u: round 18, 19, 20\nv: all rounds\nw: round 20\n')
    expect(verdict([...rounds('u', [], 17), cut]).reasons).toEqual(['incomplete: 17 of 20 rounds'])
    // Before the build ended.
    expect(verdict([], { units: {} })).toMatchObject({ red: true, reasons: ['incomplete: 0 of 20 rounds'], text: expect.stringContaining('u: all rounds') as string })
  })

  test('tests per round counts the failed ones, and only in rounds with a complete result', () => {
    const row = (results: Result[]): string => /^\| u \| .*$/m.exec(verdict(results).text)![0]
    expect(row(rounds('u'))).toContain('| u | 20 | 2 |')
    expect(row(rounds('u').map((r) => ({ ...r, failed: ['u > c'], ran: { u: [] }, failedTests: 1 })))).toContain('| u | 20 | 1 |')
    expect(row(rounds('u').map((r) => r.round === 3 ? { ...r, failed: ['u > c'], failedTests: 1 } : r))).toContain('| u | 20 | 3 |')
    const cut = rounds('u').map(({ ran: _, ...r }) => ({ ...r, code: 1, failed: ['u > a'] }))
    expect(row(cut)).toContain('| u | 20 | - |')
    expect(row([...cut.slice(0, 19), rounds('u')[19]!])).toContain('| u | 20 | 2 |')
  })

  test('a round that was cut off never counts, and what failed in it is named', () => {
    const cut: Result = { unit: 'u', round: 19, code: null, seconds: 1, stopped: 'job', failed: ['t'] }
    const parts = [19, 20].map((round) => partOf([{ ...last, round }]))
    const { red, reasons, text } = judge(firstOf([...rounds('u', [], 18), cut], planned), parts, ['success', 'success'])
    expect([red, reasons]).toEqual([true, ['1 failed at least once', 'incomplete: 19 of 20 rounds']])
    expect(text).toContain('t: round 19\n')
    expect(judge(firstOf([...rounds('u', [], 18), { ...cut, failed: [] }], planned), parts, ['success', 'success']).red).toBe(true)
  })

  test('a missing part is red, also the first', () => {
    expect(judge(firstOf(rounds('u', [], 18), planned), [partOf([{ ...last, round: 19 }]), undefined], ['success', 'failure'])).toMatchObject({ red: true, reasons: ['missing: part 2 of 2 left no result', 'incomplete: 19 of 20 rounds'] })
    expect(judge(undefined, [], ['cancelled', 'skipped'])).toMatchObject({ red: true, reasons: ['missing: the first job left no result'] })
  })

  test('a broken part is red and says why, also when only GitHub knows', () => {
    expect(judge(firstOf(rounds('u', [], 18), planned), [partOf([], 'no build'), partOf([])], ['success', 'failure'])).toMatchObject({ red: true, reasons: ['broken: no build', 'incomplete: 18 of 20 rounds'] })
    for (const jobs of [['failure', 'skipped'], ['cancelled', 'skipped'], ['skipped', 'skipped'], ['success', 'failure'], ['success', ''], []])
      expect(judge(firstOf(rounds('u')), [], jobs)).toMatchObject({ red: true, reasons: ['broken: a job before this one did not succeed, its log says why'] })
  })

  test('a failure in one round is red and lists every round', () => {
    const { red, reasons, text } = verdict(rounds('u', [2, 7, 20]))
    expect([red, reasons]).toEqual([true, ['1 failed at least once']])
    expect(text).toContain('t: round 2 (slow), 7, 20\n')
    expect(text).not.toContain('Not run')
  })

  test('rounds that another job did not get to count as incomplete beside a hang', () => {
    const [cut, hung] = (['job', 'limit'] as const).map((stopped) => ({ ...resultOf('u', 17, { code: null, seconds: 180, stopped }, () => ({ failed: [] })) }))
    const plan = { parts: [[17, 18], [19, 20]].map((own) => own.map((round) => ({ unit: 'u', round }))) }
    const reasons = (one: Result[], two: Result[]): string[] => judge(firstOf(rounds('u', [], 16), plan), [partOf(one), partOf(two)], ['success', 'success']).reasons
    // The hang left out round 18, but not what the other job had.
    expect(reasons([hung!], rounds('u').slice(18))).toEqual(['1 failed at least once'])
    expect(reasons([hung!], [])).toEqual(['1 failed at least once', 'incomplete: 18 of 20 rounds'])
    expect(reasons([hung!], [{ ...cut!, round: 19 }])).toEqual(['1 failed at least once', 'incomplete: 18 of 20 rounds'])
  })

  test('a test that is missing in one of two files with the same names is named with its file', () => {
    const results = rounds('p').map((r) => ({ ...r, ran: { 'a.test.ts': r.round === 20 ? [] : ['x'], 'b.test.ts': ['x'] } }))
    expect(verdict(results, { selection: selectionOf('a.test.ts', 'b.test.ts'), units: { p: ['a.test.ts', 'b.test.ts'] } })).toMatchObject({ red: true, reasons: ['not the same tests in every round'], text: expect.stringContaining('p > a.test.ts > x: not in round 20\n') as string })
  })

  describe('beside a test that fails', () => {
    // A program with two files. `a` says what passed in the first one, `b` in which rounds the test of the second one fails.
    const told = (a: (round: number) => string[], b: (round: number) => boolean, inB = 'b.test.ts > y'): string => {
      const y = 'y (1:1) ["",1,["y"]]'
      const results = rounds('p').map((r) => ({ ...r, failed: b(r.round) ? [inB] : [], ran: { 'a.test.ts': a(r.round), 'b.test.ts': b(r.round) ? [] : [y] }, places: { 'a.test.ts': placesOf(...a(r.round)), 'b.test.ts': placesOf(y) } }))
      const { red, text } = verdict(results, { selection: selectionOf('a.test.ts', 'b.test.ts'), units: { p: ['a.test.ts', 'b.test.ts'] } })
      expect(red).toBe(true)
      return text
    }
    const x = 'x (1:1) ["",1,["x"]]'
    const NOTHING = '**Ran no test**'
    const UNSTEADY = '**Did not pass in every round**'

    test('a file whose tests are all skipped is named, and what fails in every round too', () => {
      const text = told(() => [], () => true)
      expect(text).toContain(`b.test.ts > y: round ${['1', '2 (slow)', ...Array.from({ length: 18 }, (_, i) => i + 3)].join(', ')}\n`)
      expect(text).toContain('led to it:\n\n```text\na.test.ts\n```')
      expect(text).not.toContain(UNSTEADY)
    })

    test('a file ran no test when its suite fails before them', () => {
      expect(told(() => [x], () => true, 'b.test.ts > s: an error in the suite, outside of its tests')).toContain('led to it:\n\n```text\nb.test.ts\n```')
    })

    test('a test that only passes in the round of the failure ran, but not in every round', () => {
      const text = told((round) => round === 3 ? [x] : [], (round) => round === 3)
      expect(text).not.toContain(NOTHING)
      expect(text).toContain(`p > a.test.ts > ${x}: not in round 1, 2 (slow), 4, `)
      // The failed one is only among the failures.
      expect(text).not.toContain('p > b.test.ts')
    })

    test('a test that is missing in the round of the failure is named', () => {
      const text = told((round) => round === 3 ? [] : [x], (round) => round === 3)
      expect(text).toContain(`p > a.test.ts > ${x}: not in round 3\n`)
      expect(text).not.toContain('p > b.test.ts')
    })

    // Random files with a fixed seed. Their tests, one on each line and some with the same title, pass, fail, skip themselves or
    // are not there.
    test('the list names every test that passed once in the rounds in which it was skipped or missing, never where it failed, and not where it passed beside a failed one with its title', () => {
      let seed = 1
      const pick = <T>(from: T[]): T => {
        seed = seed * 48271 % 2147483647
        return from[seed % from.length]!
      }
      let hidden = 0
      let moved = 0
      for (let n = 0; n < 200; n++) {
        const titles = [1, 2, 3, 4].map(() => pick(['x', 'y']))
        const files = Array.from({ length: 20 }, () => titles.map((title, line) => ({ titles: [title], place: `${line}:1`, state: pick(['passed', 'passed', 'passed', 'failed', 'skipped', 'missing']) })))
        const { text } = verdict(files.map((tests, i) => resultOf('a.test.ts', i + 1, { code: 1, seconds: 1 }, () => readVitestResult(
          `${JSON.stringify({ reason: 'failed', files: [{ file: '/r/a.test.ts', project: '', tests: tests.filter((t) => t.state !== 'missing') }] })}\n`,
          'a.test.ts',
          '/r',
          ['a.test.ts'],
        ))), { selection: selectionOf('a.test.ts'), units: { 'a.test.ts': ['a.test.ts'] } })
        const named = [...text.matchAll(/^a\.test\.ts > \w \((\d):1\) .*: not in round (.*)$/gm)].map(([, line, list]) => ({ line: Number(line), rounds: list!.split(', ').map((r) => Number.parseInt(r)) }))
        for (const [line] of titles.entries()) {
          const inState = (...states: string[]): number[] => files.flatMap((tests, i) => states.includes(tests[line]!.state) ? [i + 1] : [])
          const own = named.filter((l) => l.line === line).flatMap((l) => l.rounds)
          const out = inState('skipped', 'missing')
          expect([n, line, out.filter((round) => !own.includes(round))]).toEqual([n, line, []])
          expect([n, line, inState('failed').filter((round) => own.includes(round))]).toEqual([n, line, []])
          const besideFailed = (round: number): boolean => files[round - 1]!.some((t, other) => other !== line && t.state === 'failed' && t.titles[0] === titles[line])
          expect([n, line, inState('passed').filter((round) => besideFailed(round) && own.includes(round))]).toEqual([n, line, []])
          hidden += out.filter(besideFailed).length
          moved += inState('failed').filter((round) => files[round - 1]!.slice(0, line).some((t) => t.state === 'missing')).length
        }
      }
      // Both cases are among them.
      expect([hidden > 100, moved > 100]).toEqual([true, true])
    })

    test('titles that look like an id do not mix up tests', () => {
      const told = (...titles: string[][]): string => {
        const all = titles.map((own, line) => ({ titles: own, place: `${line + 1}:1`, state: 'passed' }))
        // In round 3 the first test is missing, so the others move up, and the last one fails.
        return verdict(Array.from({ length: 20 }, (_, i) => i === 2 ? [...all.slice(1, -1), { ...all.at(-1)!, state: 'failed' }] : all).map((tests, i) => resultOf('a.test.ts', i + 1, { code: 1, seconds: 1 }, () => readVitestResult(
          `${JSON.stringify({ reason: 'failed', files: [{ file: '/r/a.test.ts', project: '', tests }] })}\n`,
          'a.test.ts',
          '/r',
          ['a.test.ts'],
        ))), { selection: selectionOf('a.test.ts'), units: { 'a.test.ts': ['a.test.ts'] } }).text
      }
      for (const text of [told(['z'], ['a [', ',5,[b,1]'], ['a [', ',5,[b,1]']), told(['z'], ['x'], ['x (2:1) ["",2,["x"]]'])]) {
        expect(text).toContain('a.test.ts > z (1:1) ["",1,["z"]]: not in round 3\n')
        expect(text).not.toMatch(/ \((?:2|3):1\) .*: not in round 3$/m)
      }
    })

    test('a failure only stands for the test with exactly its name', () => {
      expect(told(() => [x], (round) => round === 3, 'b.test.ts > y (1')).toContain('p > b.test.ts > y (1:1) ["",1,["y"]]: not in round 3\n')
      expect(told(() => [x], (round) => round === 3, 'b.test.ts')).toContain('p > b.test.ts > y (1:1) ["",1,["y"]]: not in round 3\n')
    })

    test('a Rust test that fails is not named again', () => {
      const own = rounds('v (lib)').map((r) => ({ ...r, failed: r.round === 3 ? ['v (lib) > m::a'] : [], ran: { v: r.round === 3 ? [] : ['m::a', ...r.round === 4 ? [] : ['m::b']] }, places: { v: placesOf('m::a', ...[3, 4].includes(r.round) ? [] : ['m::b']) } }))
      const { text } = verdict(own, { selection: selectionOf('v'), units: { 'v (lib)': ['v'] } })
      expect(text).not.toContain('v (lib) > v > m::a')
      expect(text).toContain('v (lib) > v > m::b: not in round 3, 4\n')
      const always = own.map((r) => ({ ...r, failed: ['v (lib) > m::a'], ran: { v: [] } }))
      expect(verdict(always, { selection: selectionOf('v'), units: { 'v (lib)': ['v'] } }).text).not.toContain(NOTHING)
    })

    test('a round without a complete result says nothing about what passed', () => {
      const { ran: _, ...cut } = resultOf('u', 20, { code: 1, seconds: 1 }, () => ({ failed: [] }))
      expect(verdict([...rounds('u', [], 19), cut]).text).not.toContain(UNSTEADY)
    })
  })

  test('a program that passed its limit is a failure, not incomplete, and names the rounds that did not run', () => {
    const hung = resultOf('u', 18, { code: null, seconds: 180, stopped: 'limit' }, () => ({ failed: [] }))
    const { red, reasons, text } = verdict([...rounds('u', [], 17), hung])
    expect([red, reasons]).toEqual([true, ['1 failed at least once']])
    expect(text).toContain('u: stopped after 3 minutes: round 18\n')
    expect(text).toContain('u: round 19, 20\n')
  })

  test('tests that did not pass in every round are red and named', () => {
    const { red, reasons, text } = verdict(rounds('u').map((r) => r.round === 2 ? { ...r, ran: { u: ['a'] } } : r))
    expect([red, reasons]).toEqual([true, ['not the same tests in every round']])
    expect(text).toContain('\nu > b: not in round 2 (slow)\n')
  })

  test('names what ran no test beside others, and is red when nothing ran', () => {
    const none = rounds('v').map((r) => ({ ...r, ran: { v: [] } }))
    const { red, reasons, text } = verdict([...rounds('u'), ...none], { selection: selectionOf('u', 'v'), units: { u: ['u'], v: ['v'] } })
    expect([red, reasons]).toEqual([false, ['no failure in 20 rounds, but 1 ran no test']])
    expect(text).toContain('**Ran no test**, although a changed file led to it:\n\n```text\nv\n```')
    // Two programs of one crate.
    const two = [...rounds('v (lib)').map((r) => ({ ...r, ran: { v: ['x'] } })), ...none.map((r) => ({ ...r, unit: 'v (main)' }))]
    expect(verdict(two, { selection: selectionOf('v'), units: { 'v (lib)': ['v'], 'v (main)': ['v'] } })).toMatchObject({ red: false, text: expect.stringContaining('led to it:\n\n```text\nv (main)\n```') as string })
    expect(verdict(none, { selection: selectionOf('v'), units: { v: ['v'] } })).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
  })

  test('a crate without tests in src is named and never red', () => {
    const src = 'crates/one/src'
    const none = rounds(`${src} (lib)`).map((r) => ({ ...r, ran: { [src]: [] } }))
    const { red, reasons, text } = verdict(none, { selection: selectionOf(src), units: { [`${src} (lib)`]: [src] } })
    expect([red, reasons]).toEqual([false, ['no failure in 20 rounds, but 1 ran no test']])
    expect(text).toContain('**Ran no test**, although a changed file led to it:\n\n```text\ncrates/one/src (lib)\n```')
    // Still red when a chosen file ran none either, and when a round is missing.
    const file = 'crates/one/tests/a.rs'
    const both = [...none, ...rounds(file).map((r) => ({ ...r, ran: { [file]: [] } }))]
    expect(verdict(both, { selection: selectionOf(src, file), units: { [`${src} (lib)`]: [src], [file]: [file] } })).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
    const passing = none.map((r) => ({ ...r, ran: { [src]: ['x'] } }))
    expect(verdict([...passing, ...both.slice(20)], { selection: { ...selectionOf(src, file), direct: [file] }, units: { [`${src} (lib)`]: [src], [file]: [file] } })).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
    // They count when a changed file from elsewhere led to them.
    const led: Selection = { chosen: { [src]: ['crates/one/tests/data/a.txt'], [file]: ['crates/one/tests/data/a.txt'] }, direct: [src, file], unmatched: [], removed: [] }
    expect(verdict([...passing, ...both.slice(20)], { selection: led, units: { [`${src} (lib)`]: [src], [file]: [file] } })).toMatchObject({ red: false, reasons: ['no failure in 20 rounds, but 1 ran no test'] })
    // Nor do files that only a change inside src chose.
    const other = 'crates/two/tests/b.rs'
    const selection: Selection = { chosen: { [other]: [`${src}/lib.rs`], [file]: [`${src}/lib.rs`, file] }, direct: [file], unmatched: [], removed: [] }
    expect(verdict([...rounds(other), ...both.slice(20)], { selection, units: { [other]: [other], [file]: [file] } })).toMatchObject({ red: true, reasons: ['broken: the chosen files ran no test'] })
    // A Vitest file inside src is a chosen file like any other.
    const vitest = `${src}/a.test.ts`
    expect(verdict(rounds(vitest).map((r) => ({ ...r, ran: { [vitest]: [] } })), { selection: selectionOf(vitest), units: { [vitest]: [vitest] } }).red).toBe(true)
    expect(verdict(none.slice(1), { selection: selectionOf(src), units: { [`${src} (lib)`]: [src] } }).red).toBe(true)
  })
})

describe('the jobs', () => {
  let dir: string
  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), 'iso4-repeat-test-'))
  })
  afterEach(() => rmSync(dir, { recursive: true }))
  const run = (...args: string[]): { status: number | null, stdout: string } =>
    spawnSync(process.execPath, [resolve(import.meta.dirname, '../repeat-tests.ts'), ...args], { encoding: 'utf8', env: { ...process.env, GITHUB_STEP_SUMMARY: '' } })
  const keep = (first: First): void => writeFileSync(join(dir, 'first.json'), JSON.stringify(first))

  test.each<[string, Partial<Result>, number, string]>([
    ['a failure', { failed: ['t'] }, 1, 'Repeated tests: 1 failed at least once'],
    ['a round that did not end', { stopped: 'job' }, 1, 'Repeated tests: incomplete: 19 of 20 rounds'],
    ['nothing wrong', {}, 0, 'Repeated tests: no failure in 20 rounds'],
  ])('the summary after %s', (_, more, code, heading) => {
    keep(firstOf([...rounds('u', [], 19), { ...rounds('u')[19]!, ...more }]))
    const { status, stdout } = run('summary', dir, 'success skipped')
    expect(status).toBe(code)
    expect(stdout).toContain(`### ${heading}\n`)
    expect(stdout.includes('::error::')).toBe(code === 1)
  })

  test.each<[string, string, Part]>([
    ['is cut off', '{"started":0,"results":[', partOf([])],
    ['is from an earlier run', '', { ...partOf([rounds('u')[19]!]), started: 1 }],
  ])('a part whose file %s counts as missing', (_, text, part) => {
    keep(firstOf(rounds('u', [], 19), { parts: [[{ unit: 'u', round: 20 }]] }))
    writeFileSync(join(dir, 'part-1.json'), text || JSON.stringify(part))
    expect(run('summary', dir, 'success success')).toMatchObject({ status: 1, stdout: expect.stringContaining('### Repeated tests: missing: part 1 of 1 left no result, incomplete: 19 of 20 rounds') as string })
    writeFileSync(join(dir, 'part-1.json'), JSON.stringify({ ...part, started: 0, results: [rounds('u')[19]!] }))
    expect(run('summary', dir, 'success success').status).toBe(0)
  })

  test('a part without the program of its turn is red', () => {
    keep(firstOf(rounds('u', [], 19), { units: { u: ['scripts/tests/repeat-tests.test.ts'] }, parts: [[{ unit: 'u', round: 20 }]] }))
    expect(run('part', dir, '1', `${Math.ceil(Date.now() / 1000) + 60}`)).toMatchObject({ status: 1, stdout: expect.stringContaining('::error::broken: this job did not build u') as string })
    expect(run('summary', dir, 'success failure')).toMatchObject({ status: 1, stdout: expect.stringContaining('### Repeated tests: broken: this job did not build u, incomplete: 19 of 20 rounds') as string })
  })
})
