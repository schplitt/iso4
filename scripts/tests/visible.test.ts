import { execFileSync } from 'node:child_process'
import { cpSync, globSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { afterAll, afterEach, beforeAll, beforeEach, expect, test } from 'vitest'
import { missingTypes, problems, remark, visibleLists, write } from '../visible.ts'

const REPO = resolve(import.meta.dirname, '../..')
const SANDBOX = 'packages/iso4-sandbox/__snapshots__/visible.txt'
const FETCH = 'packages/iso4-fetch/__snapshots__/visible.txt'

let fresh: string
let root: string

// A copy of the code with fresh lists.
beforeAll(() => {
  fresh = mkdtempSync(join(tmpdir(), 'iso4-visible-'))
  for (const part of ['packages', 'crates'])
    cpSync(join(REPO, part), join(fresh, part), { recursive: true, filter: (path) => !/\/(?:node_modules|target|vendor|dist|bin|bench|benches|tests|testdata)$/.test(path) })
  write(fresh)
})

afterAll(() => {
  rmSync(fresh, { recursive: true })
})

// What each test changes.
beforeEach(() => {
  root = mkdtempSync(join(tmpdir(), 'iso4-visible-'))
  cpSync(fresh, root, { recursive: true })
})

afterEach(() => {
  rmSync(root, { recursive: true })
})

// The line of a list that starts like this.
const line = (list: string, start: string): string => readFileSync(join(fresh, list), 'utf8').split('\n').find((text) => text.startsWith(start))!

function edit(path: string, from: string | RegExp, to: string): void {
  const text = readFileSync(join(root, path), 'utf8')
  const changed = text.replace(from, to)
  expect(changed, `${path} has no ${from}`).not.toBe(text)
  writeFileSync(join(root, path), changed)
}

const git = (...args: string[]): string => execFileSync('git', args, { cwd: root, encoding: 'utf8' })

// Makes the copy a repository with everything in one commit.
function commit(): void {
  mkdirSync(join(root, '.changeset'))
  cpSync(join(REPO, '.changeset/config.json'), join(root, '.changeset/config.json'))
  git('init', '--quiet')
  git('add', '.')
  git('-c', 'user.name=t', '-c', 'user.email=t@localhost', '-c', 'commit.gpgsign=false', 'commit', '--quiet', '--message', 'base')
}

// The lines that differ between the lists on disk and the code, without the file name.
const changes = (): string[] => problems(root).flatMap((message) => message.split('\n').slice(1).map((line) => line.trim()))

test('fresh lists pass', () => {
  expect(problems(root)).toEqual([])
})

test('an old list fails', () => {
  const now = line(FETCH, 'limit | SafeFetchOptions.timeoutMs')
  edit(FETCH, now, 'limit | SafeFetchOptions.timeoutMs | 1 ms')
  expect(problems(root)).toEqual([[
    `${FETCH} is old. Run \`pnpm visible\` and commit it.`,
    '  - limit | SafeFetchOptions.timeoutMs | 1 ms',
    `  + ${now}`,
  ].join('\n')])
})

test.each([
  ['packages/iso4-sandbox/src/index.ts', /DEFAULT_MAX_QUEUED_RUNS = .*/, 'DEFAULT_MAX_QUEUED_RUNS = 7 * 1000 + 7', SANDBOX, 'limit | SandboxOptions.maxQueuedRuns | '],
  ['packages/iso4-fetch/src/index.ts', /options\.timeoutMs \?\? .*/, 'options.timeoutMs ?? 7_007', FETCH, 'limit | SafeFetchOptions.timeoutMs | '],
  ['crates/types/src/visible-values.txt', /maxBridgeCalls \| \d+/, 'maxBridgeCalls | 7007', SANDBOX, 'limit | ResourceLimits.maxBridgeCalls | '],
])('a changed default in %s is a changed line', (path, from, to, list, start) => {
  const old = line(list, start)
  edit(path, from, to)
  expect(changes()).toEqual([`- ${old}`, `+ ${old.replace(/\| \d+/, '| 7007')}`])
})

test('a new error code is a new line, with or without a type', () => {
  edit('packages/iso4-sandbox/src/types.ts', '  | \'ERR_INTERNAL\'', '  | \'ERR_NEW\'\n  | \'ERR_INTERNAL\'')
  edit('crates/core/src/errors.rs', 'pub enum RunError', 'const A: [&str; 2] = ["ERR_NEW", "ERR_IN_THE_SANDBOX"];\npub enum RunError')
  expect(changes()).toEqual(['+ error | ERR_IN_THE_SANDBOX | not in the types', '+ error | ERR_NEW | RunErrorCode'])
})

test('a code of Node.js the package only compares with is not listed', () => {
  edit('packages/iso4-sandbox/src/index.ts', 'const DEFAULT_MAX_QUEUED_RUNS', 'const gone = (e: any) => e.code === \'ERR_STREAM_DESTROYED\'\nconst DEFAULT_MAX_QUEUED_RUNS')
  expect(changes()).toEqual([])
})

test('a new environment variable is a new line', () => {
  edit('packages/iso4-fetch/src/index.ts', 'const REDIRECT_STATUSES', 'const proxy = process.env[\'HTTPS_PROXY\']\nconst { HTTP_PROXY, NO_PROXY: none } = process.env\nconst REDIRECT_STATUSES')
  writeFileSync(join(root, 'packages/iso4-fetch/src/proxy.ts'), 'import { env, env as variables } from \'node:process\'\nexport const a = [env.BY_IMPORT, variables[\'BY_ALIAS\']]\n')
  // Another `env` in another file.
  writeFileSync(join(root, 'packages/iso4-fetch/src/other.ts'), 'const env = { MINE: 1 }\nexport const b = env.MINE\n')
  edit('packages/iso4-sandbox/src/index.ts', 'CHILD_ENV = [', 'CHILD_ENV = [\'NEW\', ')
  edit('crates/core/src/engine.rs', '"ISO4_V8_TRACE"', '"ISO4_TRACE"')
  edit('crates/core/src/engine.rs', 'pub fn trace_enabled', 'const B: &str = "BY_CONSTANT";\nfn a() { std::env::var_os("OTHER"); std::env::var(B); }\npub fn trace_enabled')
  expect(changes()).toEqual([
    '+ env | BY_ALIAS | read by the package',
    '+ env | BY_IMPORT | read by the package',
    '+ env | HTTPS_PROXY | read by the package',
    '+ env | HTTP_PROXY | read by the package',
    '+ env | NO_PROXY | read by the package',
    '- env | ISO4_V8_TRACE | read by the runtime',
    '+ env | BY_CONSTANT | read by the runtime',
    '+ env | ISO4_TRACE | read by the runtime',
    '+ env | NEW | passed on to the runtime',
    '+ env | OTHER | read by the runtime',
  ])
})

test('what only tests use is not listed', () => {
  edit('crates/core/src/link.rs', /$/, '\n#[cfg(test)]\nmod more_tests {\n    const A: [&str; 2] = ["ERR_MADE_UP", "ISO4_MADE_UP"];\n}\n#[cfg(test)]\nfn helper() {\n    std::env::var("MADE_UP");\n}\n')
  edit('crates/core/src/engine.rs', 'pub fn trace_enabled', 'const B: &str = "ISO4_TEST_B";\nfn a() { std::env::var_os(B); std::env::var("ISO4_BENCH_A"); }\npub fn trace_enabled')
  edit('crates/core/src/v8/testsupport.rs', /$/, '\nconst A: &str = "ERR_MADE_UP";\n')
  expect(changes()).toEqual([])
})

test('a removed entry point is a removed line', () => {
  edit('packages/iso4-sandbox/package.json', /,\s*"\.\/utils": \{[^}]*\}/, '')
  expect(changes()).toEqual(['- entry | ./utils'])
})

test('a new switch between our programs is listed apart', () => {
  edit('crates/server/src/main.rs', '"--cores" if', '"--new" => {}\n            "--cores" if')
  expect(changes()).toEqual(['+ argument | server | --new'])
  const [promised, internal] = visibleLists(root).get(SANDBOX)!.split('No promise to users.')
  expect(promised).not.toContain('--new')
  expect(internal).toContain('--new')
})

test('what has no value yet is shown and fails', () => {
  const old = line(SANDBOX, 'limit | SandboxOptions.hostReserveMb')
  edit('packages/iso4-sandbox/src/types.ts', '  maxQueuedRuns?: number', '  maxQueuedRuns?: number\n  maxNew?: number')
  edit('packages/iso4-sandbox/src/visible-values.txt', '=DEFAULT_HOST_RESERVE_MB', '=GONE')
  edit('crates/core/src/v8/globals.rs', 'const ISO4_RUNTIME_SPECIFIER', 'const NEW_SPECIFIER: &str = "iso4:new";\npub(super) const ISO4_RUNTIME_SPECIFIER')
  expect(changes()).toEqual([
    `- ${old}`,
    `+ ${old.replace(/\| \d+/, '| ?')}`,
    '+ module | iso4:new | ?',
    '+ option | SandboxOptions.maxNew | ?',
  ])
  expect(write(root)).toHaveLength(3)
})

test('a unit in the name of a limit is the unit of its value', () => {
  for (const table of globSync('{crates,packages}/*/src/visible-values.txt', { cwd: REPO })) {
    for (const row of readFileSync(join(REPO, table), 'utf8').split('\n').filter((text) => text.startsWith('limit | '))) {
      const [, name, value] = row.split(' | ')
      for (const text of [name!.includes(' ') ? '' : name!, value!.split(' ')[0]!.replace(')', '')]) {
        const unit = /(?:Ms|_MS|Bytes|_BYTES|Mb|_MB)$/.exec(text)?.[0].replace('_', '').toLowerCase()
        if (unit)
          expect(value!.toLowerCase().split(' '), row).toContain(unit)
      }
    }
  }
})

test('other variables of the same name and renamed ones change nothing', () => {
  edit('packages/iso4-fetch/src/index.ts', 'const timeoutMs = options.timeoutMs', 'const otherName = options.timeoutMs')
  edit('packages/iso4-fetch/src/index.ts', 'const REDIRECT_STATUSES', 'function other(timeoutMs = 5, REDIRECT_STATUSES = 1) { const maxRedirects = 7; const b = rule.timeoutMs ?? 99 }\nconst REDIRECT_STATUSES')
  expect(problems(root)).toEqual([])
})

test('a list that belongs to no public package fails until it is made again', () => {
  edit('packages/iso4-fetch/package.json', '"version"', '"private": true, "version"')
  expect(problems(root)).toEqual([`${FETCH} belongs to no public package. Run \`pnpm visible\` and commit it.`])
  expect(write(root)).toEqual([])
})

test('a row for an option that is gone fails', () => {
  edit('packages/iso4-fetch/src/types.ts', '  pinDns?: boolean', '')
  expect(problems(root).join('\n')).toContain('SafeFetchOptions.pinDns | ? not in the code any more')
})

test('moving code changes nothing', () => {
  const index = 'packages/iso4-sandbox/src/index.ts'
  edit(index, /const DEFAULT_MAX_QUEUED_RUNS = .*\n/, 'import { DEFAULT_MAX_QUEUED_RUNS } from \'./moved\'\n')
  const [env, queued] = [/CHILD_ENV = .*/, /DEFAULT_MAX_QUEUED_RUNS = .*/].map((text) => text.exec(readFileSync(join(fresh, index), 'utf8'))![0])
  edit(index, /const CHILD_ENV = .*\n/, '')
  writeFileSync(join(root, 'packages/iso4-sandbox/src/moved.ts'), `export const ${env}\nexport const ${queued}\n`)
  edit('packages/iso4-sandbox/src/types.ts', '  \'ERR_USER_CODE\'\n  | \'ERR_MEMORY_LIMIT\'', '  \'ERR_MEMORY_LIMIT\'\n  | \'ERR_USER_CODE\'')
  renameSync(join(root, 'crates/core/src/errors.rs'), join(root, 'crates/types/src/errors.rs'))
  renameSync(join(root, 'crates/server/src/hardening.rs'), join(root, 'crates/core/src/hardening.rs'))
  expect(problems(root)).toEqual([])
})

test('an entry point without its types in git is named', () => {
  commit()
  expect(missingTypes(root)).toEqual([])
  const gone = ['packages/iso4-sandbox/__snapshots__/tsnapi/utils.snapshot.d.ts', 'packages/iso4-v8-linux-x64-gnu/__snapshots__/tsnapi/index.snapshot.js']
  git('rm', '--quiet', '--cached', ...gone)
  expect(missingTypes(root)).toEqual(gone.map((path) => `${path} is not in git: every entry point needs its types there.`))
})

const NOTHING = '### Nothing users can notice changed without a changeset\n'

function changeset(...names: string[]): void {
  writeFileSync(join(root, '.changeset/new.md'), `---\n${names.map((name) => `'${name}': patch`).join('\n')}\n---\n\nfix: x\n`)
  git('add', '--intent-to-add', '.')
}

test('a changed list without a changeset gets a remark', () => {
  commit()
  expect(remark(root, 'HEAD')).toBe(NOTHING)
  edit(SANDBOX, 'error | ERR_ABORTED | RunErrorCode\n', '')
  const timeout = line(FETCH, 'limit | SafeFetchOptions.timeoutMs')
  edit(FETCH, timeout, timeout.replace(/\d+ ms/, '7 ms'))
  edit('packages/iso4-fetch/__snapshots__/tsnapi/index.snapshot.js', 'export function createSafeFetcher(_) {}\n', '')
  expect(remark(root, 'HEAD')).toBe(`### Users can notice a change that has no changeset

\`@iso4/fetch\`

\`\`\`diff
  types: tsnapi/index.snapshot.js
- ${timeout}
+ ${timeout.replace(/\d+ ms/, '7 ms')}
\`\`\`

\`@iso4/sandbox\`

\`\`\`diff
- error | ERR_ABORTED | RunErrorCode
\`\`\`

Only a remark, the job stays green. \`pnpm changeset\` adds one.
`)
  changeset('@iso4/sandbox')
  expect(remark(root, 'HEAD')).not.toContain('@iso4/sandbox')
  expect(remark(root, 'HEAD')).toContain('@iso4/fetch')
  changeset('@iso4/sandbox', '@iso4/fetch')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test('a changeset for the sandbox is enough for the platform packages', () => {
  commit()
  edit('packages/iso4-v8-linux-x64-gnu/__snapshots__/visible.txt', '>=24.0.0', '>=26.0.0')
  expect(remark(root, 'HEAD')).toContain('`@iso4/v8-linux-x64-gnu`')
  changeset('@iso4/sandbox')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test('a switch between our programs needs no changeset, nor does a new header', () => {
  commit()
  edit(SANDBOX, 'argument | server | --cores\n', '')
  edit(SANDBOX, '# Made by', '# Written by')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test('a changeset that was there before does not count', () => {
  commit()
  changeset('@iso4/sandbox')
  git('-c', 'user.name=t', '-c', 'user.email=t@localhost', '-c', 'commit.gpgsign=false', 'commit', '--quiet', '--all', '--message', 'old changeset')
  edit(SANDBOX, 'error | ERR_ABORTED | RunErrorCode\n', '')
  expect(remark(root, 'HEAD')).toContain('ERR_ABORTED')
  git('mv', '.changeset/new.md', '.changeset/renamed.md')
  expect(remark(root, 'HEAD')).toContain('ERR_ABORTED')
  edit('.changeset/renamed.md', 'fix: x', 'fix: y')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test.each([
  ['new.md', '"@iso4/sandbox": patch # why'],
  ['agents.md', '\'@iso4/sandbox\': \'minor\''],
])('%s with the line %s is a changeset', (file, text) => {
  commit()
  edit(SANDBOX, 'error | ERR_ABORTED | RunErrorCode\n', '')
  writeFileSync(join(root, '.changeset', file), `---\n${text}\n---\n\nfix: x\n`)
  git('add', '--intent-to-add', '.')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test('a changeset with Windows line ends counts', () => {
  commit()
  edit(SANDBOX, 'error | ERR_ABORTED | RunErrorCode\n', '')
  changeset('@iso4/sandbox')
  edit('.changeset/new.md', /\n/g, '\r\n')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test('packages are compared by name', () => {
  commit()
  renameSync(join(root, 'packages/iso4-fetch'), join(root, 'packages/moved'))
  expect(remark(root, 'HEAD')).toBe(NOTHING)
  edit('packages/moved/package.json', '"@iso4/fetch"', '"@iso4/new"')
  expect(remark(root, 'HEAD')).toContain('`@iso4/fetch`\n\n```diff\n  types: tsnapi/index.snapshot.d.ts\n  types: tsnapi/index.snapshot.js\n- entry | .\n')
  expect(remark(root, 'HEAD')).toContain('`@iso4/new`\n\n```diff\n  types: tsnapi/index.snapshot.d.ts\n  types: tsnapi/index.snapshot.js\n+ entry | .\n')
  edit('packages/moved/package.json', '"version"', '"private": true, "version"')
  expect(remark(root, 'HEAD')).not.toContain('@iso4/new')
})

test.each([
  ['removed', () => rmSync(join(root, 'packages/iso4-fetch'), { recursive: true })],
  ['made private', () => edit('packages/iso4-fetch/package.json', '"version"', '"private": true, "version"')],
])('a package that is %s gets a remark', (_, change) => {
  commit()
  change()
  expect(remark(root, 'HEAD')).toContain('`@iso4/fetch`\n\n```diff\n  types: tsnapi/index.snapshot.d.ts\n  types: tsnapi/index.snapshot.js\n- entry | .\n')
})

test.each([
  ['.draft.md', 'patch'],
  ['README.md', 'patch'],
  ['AGENTS.md', 'patch'],
  ['folder/new.md', 'patch'],
  ['new.md', 'typo'],
  ['new.md', 'patch#comment'],
])('%s with the version %s is no changeset', (file, version) => {
  commit()
  edit(SANDBOX, 'error | ERR_ABORTED | RunErrorCode\n', '')
  mkdirSync(join(root, '.changeset/folder'))
  writeFileSync(join(root, '.changeset', file), `---\n'@iso4/sandbox': ${version}\n---\n\nfix: x\n`)
  git('add', '--intent-to-add', '--force', '.')
  expect(remark(root, 'HEAD')).toContain('ERR_ABORTED')
})

test('a base without lists and snapshots of other tests get no remark', () => {
  rmSync(join(root, FETCH))
  commit()
  writeFileSync(join(root, FETCH), 'entry | .\n')
  mkdirSync(join(root, 'packages/iso4-fetch/tests/__snapshots__'), { recursive: true })
  writeFileSync(join(root, 'packages/iso4-fetch/tests/__snapshots__/a.snap'), 'a')
  git('add', '.')
  expect(remark(root, 'HEAD')).toBe(NOTHING)
})

test('types of a nested entry point are compared', () => {
  commit()
  mkdirSync(join(root, 'packages/iso4-fetch/__snapshots__/tsnapi/a'))
  writeFileSync(join(root, 'packages/iso4-fetch/__snapshots__/tsnapi/a/b.snapshot.js'), 'text')
  expect(remark(root, 'HEAD')).toContain('\n  types: tsnapi/a/b.snapshot.js\n')
})

test('a file name cannot end the code block', () => {
  commit()
  writeFileSync(join(root, 'packages/iso4-fetch/__snapshots__/tsnapi/c\n```\n# d.snapshot.js'), 'text')
  expect(remark(root, 'HEAD')).toContain('\n  types: tsnapi/c?????? d.snapshot.js\n```\n')
})
