/**
 * Which processes and threads the supervisor program takes for one app
 * (docs/protocol.md §9): real Node processes ask it, and nothing is ever
 * shared where that is not certain.
 */

import { execFile } from 'node:child_process'
import { chmod, mkdir, mkdtemp, readdir, realpath, rm, symlink, writeFile } from 'node:fs/promises'
import { dirname, join } from 'node:path'
import process from 'node:process'
import { afterAll, afterEach, beforeAll, expect, test, vi } from 'vitest'
import { resolveSupervisorBinary } from '../src/binary.js'
import { VERSION } from '../src/ipc.js'

/**
 * What the program said to each one that asked, by its label.
 */
type Answers = Record<string, { answer: string, dir?: string, reason?: string }>

let root: string
let base: string

const files: Record<string, string> = {
  // Asks as a host does, and prints the answer.
  'ask.cjs': `
    const { spawnSync } = require('node:child_process')
    const { writeSync } = require('node:fs')
    const { isMainThread } = require('node:worker_threads')
    module.exports = (label) => {
      const code = process.execArgv.some((arg) => ['-e', '--eval', '-p', '--print'].includes(arg))
      const caller = !isMainThread
        ? ['--thread']
        : code || process.argv[1] === undefined ? ['--no-script'] : ['--script', process.argv[1]]
      const { stdout } = spawnSync(process.env.PROGRAM, [
        '--shared-in', process.env.BASE, '--binary', '/nowhere/iso4-v8', '--node-pid', String(process.pid),
        '--warm-budget-bytes', '1', '--host-reserve-bytes', '0',
        ...process.env.BY_DESCRIPTOR ? ['--by-descriptor'] : [],
        ...caller,
        ...isMainThread && process.connected ? ['--connected'] : [],
        ...process.execArgv.flatMap((arg) => ['--exec-arg', arg]),
      ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] })
      const [version, answer, ...rest] = stdout.trimEnd().split('\\n')
      const named = Object.fromEntries(rest.map((line) => [line.slice(0, line.indexOf(' ')), line.slice(line.indexOf(' ') + 1)]))
      writeSync(1, JSON.stringify({ label, version, answer, ...named }) + '\\n')
    }
  `,
  'app/package.json': '{}',
  // The process asks, then a thread in it.
  'app/both.cjs': `
    const { Worker, isMainThread, workerData } = require('node:worker_threads')
    const ask = require('../ask.cjs')
    if (isMainThread) {
      module.exports = (label, then) => {
        ask(label)
        new Worker(__filename, { workerData: label + ', thread' }).on('exit', then)
      }
    } else {
      ask(workerData)
    }
  `,
  'app/one.cjs': `
    const cluster = require('node:cluster')
    require('./both.cjs')(cluster.isPrimary ? 'primary' : 'worker', () => cluster.isPrimary ? cluster.fork() : process.exit())
  `,
  // Started as `node plain`.
  'app/plain.js': `require('./one.cjs')`,
  'app/primary.cjs': `
    const cluster = require('node:cluster')
    cluster.setupPrimary({ exec: require('node:path').join(__dirname, 'src/worker.cjs') })
    require('./both.cjs')('primary', () => cluster.fork())
  `,
  // Its workers get options of their own.
  'app/options.cjs': `
    const cluster = require('node:cluster')
    if (cluster.isPrimary)
      cluster.setupPrimary({ execArgv: JSON.parse(process.env.WORKER_OPTIONS) })
    require('./both.cjs')(cluster.isPrimary ? 'primary' : 'worker', () => cluster.isPrimary ? cluster.fork() : process.exit())
  `,
  // No Node process, but one that starts some as if it were a cluster.
  'app/shell.cjs': `
    require('node:child_process').spawn('sh', ['build.sh'], { stdio: ['ignore', 'inherit', 'inherit', 'ipc'] })
  `,
  'app/build.sh': `
    export NODE_UNIQUE_ID=1
    LABEL=one "$NODE" labelled.cjs
    LABEL=two "$NODE" labelled.cjs
    exit 0
  `,
  'app/labelled.cjs': `require('./both.cjs')(process.env.LABEL, () => process.exit())`,
  // A cluster worker that starts two scripts as if it were a main process.
  'app/passes-on.cjs': `
    const cluster = require('node:cluster')
    const { fork } = require('node:child_process')
    const start = (script, then) => {
      const env = { ...process.env, NODE_UNIQUE_ID: '1', LABEL: script }
      fork(__dirname + '/' + script + '.cjs', { env }).on('exit', then)
    }
    if (cluster.isPrimary)
      cluster.fork()
    else
      start('jobs', () => start('mailer', () => process.exit()))
  `,
  'app/jobs.cjs': `require('./labelled.cjs')`,
  'app/mailer.cjs': `require('./labelled.cjs')`,
  'app/src/worker.cjs': `require('../both.cjs')('worker', () => process.exit())`,
  'app/other/package.json': '{}',
  'app/other/primary.cjs': `
    const cluster = require('node:cluster')
    cluster.setupPrimary({ exec: require('node:path').join(__dirname, '../src/worker.cjs') })
    cluster.fork()
  `,
  // Not a cluster: two processes of one file, from one that starts them.
  'app/starter.cjs': `
    const { fork } = require('node:child_process')
    if (process.argv[2] === undefined) {
      fork(__filename, ['first']).on('exit', () => fork(__filename, ['second']))
    } else {
      require('../ask.cjs')(process.argv[2])
    }
  `,
  'app/title.cjs': `
    const cluster = require('node:cluster')
    if (cluster.isPrimary) {
      process.title = 'x'
      require('../ask.cjs')('primary')
      cluster.fork()
    } else {
      require('./both.cjs')('worker', () => process.exit())
    }
  `,
  'app/left.cjs': `
    const cluster = require('node:cluster')
    if (cluster.isPrimary) {
      cluster.fork()
    } else {
      process.once('disconnect', () => {
        require('../ask.cjs')('worker')
        process.exit()
      })
      cluster.worker.disconnect()
    }
  `,
  // Goes to each app's directory before it starts it.
  'moving/index.cjs': `
    const cluster = require('node:cluster')
    const next = (dirs) => {
      if (dirs.length === 0)
        return
      process.chdir(__dirname + '/' + dirs[0])
      cluster.setupPrimary({ exec: process.cwd() + '/index.cjs' })
      cluster.fork().on('exit', () => next(dirs.slice(1)))
    }
    next(['a', 'b'])
  `,
  'moving/a/index.cjs': `require('../../app/both.cjs')('a', () => process.exit())`,
  'moving/b/index.cjs': `require('../../app/both.cjs')('b', () => process.exit())`,
  // Goes to an app that has a file of its name, and runs two apps with that one.
  'app/node_modules/wanders/package.json': '{}',
  'app/node_modules/wanders/main.js': `
    const cluster = require('node:cluster')
    process.chdir('../../same')
    cluster.setupPrimary({ exec: process.cwd() + '/' + process.env.WORKER })
    cluster.fork({ LABEL: 'a' }).on('exit', () => cluster.fork({ LABEL: 'b' }))
  `,
  'app/same/main.js': `require('../both.cjs')(process.env.LABEL, () => process.exit())`,
  // The link to the release is moved between two workers.
  'releases/1/index.cjs': `
    const cluster = require('node:cluster')
    const { renameSync, symlinkSync } = require('node:fs')
    const both = require('../../app/both.cjs')
    if (cluster.isPrimary) {
      both('primary', () => cluster.fork({ LABEL: 'old' }).on('exit', () => {
        symlinkSync('2', '../releases/next')
        renameSync('../releases/next', '../releases/current')
        cluster.fork({ LABEL: 'new' })
      }))
    } else {
      both(process.env.LABEL, () => process.exit())
    }
  `,
  'releases/2/index.cjs': `require('../../app/both.cjs')(process.env.LABEL, () => process.exit())`,
  // A process manager: its wrapper runs every app.
  'app/node_modules/manager/package.json': '{}',
  'app/node_modules/manager/main.cjs': `
    const cluster = require('node:cluster')
    if (process.env.TITLE !== undefined)
      process.title = process.env.TITLE
    cluster.setupPrimary({ exec: require('node:path').join(__dirname, 'wrapper.cjs') })
    const apps = JSON.parse(process.env.APPS)
    const next = () => {
      const app = apps.shift()
      if (app !== undefined)
        cluster.fork(app).on('exit', next)
    }
    next()
  `,
  'app/node_modules/manager/wrapper.cjs': `
    delete process.env.pm2_env
    require('../../both.cjs')(process.env.LABEL, () => process.exit())
  `,
}

beforeAll(async () => {
  // The one of macOS is too long for the sockets.
  root = await realpath(await mkdtemp('/tmp/iso4-app-test-'))
  base = join(root, 'base')
  await mkdir(base)
  for (const [name, text] of Object.entries(files)) {
    await mkdir(dirname(join(root, name)), { recursive: true })
    await writeFile(join(root, name), text)
  }
})

afterEach(async () => {
  // The main processes are gone, and with them all that was started.
  await vi.waitFor(async () => {
    expect(await readdir(base)).toEqual([])
  }, { timeout: 5_000, interval: 20 })
})

afterAll(async () => {
  await rm(root, { recursive: true, force: true })
})

async function answers(args: string[], env: Record<string, string> = {}, cwd = 'app'): Promise<Answers> {
  const out = await new Promise<string>((resolve, reject) => {
    execFile(process.execPath, args, {
      cwd: join(root, cwd),
      env: { PATH: process.env['PATH'], PROGRAM: resolveSupervisorBinary(), BASE: base, ...env },
    }, (error, stdout) => error ? reject(error) : resolve(stdout))
  })
  return Object.fromEntries(out.trimEnd().split('\n').map((line) => {
    const { label, version, ...answer } = JSON.parse(line)
    expect(version).toBe(VERSION)
    return [label, answer]
  }))
}

function dirsOf(told: Answers): (string | undefined)[] {
  return Object.values(told).map(({ dir }) => dir)
}

function expectUnclear(told: Answers, reason: string): void {
  for (const answer of Object.values(told))
    expect(answer).toEqual({ answer: 'unclear', reason: expect.stringContaining(reason) })
}

test.each([
  ['one file', ['one.cjs']],
  ['a relative script, options and an inspector', ['--no-warnings', '-r', './src/../both.cjs', '--inspect=0', './one.cjs', '-x']],
  ['two files of one package', ['primary.cjs']],
  ['a script without its extension', ['plain']],
])('threads and cluster workers are one app: %s', async (_name, args) => {
  const told = await answers(args)
  expect(Object.keys(told)).toEqual(['primary', 'primary, thread', 'worker', 'worker, thread'])
  expect(told['primary']!.answer).toBe('ready')
  expect(told['worker, thread']!.answer).toBe('running')
  expect(new Set(dirsOf(told)).size).toBe(1)
  expect(dirname(told['primary']!.dir!)).toBe(base)
})

test.each([
  ['that the main process has not', ['options.cjs'], ['--no-warnings']],
  ['and the main process some with values', ['--stack-trace-limit=20', '--max-http-header-size=20000', 'options.cjs'], ['--no-warnings']],
])('workers with options %s belong to the app', async (_name, args, options) => {
  const told = await answers(args, { WORKER_OPTIONS: JSON.stringify(options) })
  expect(Object.keys(told)).toEqual(['primary', 'primary, thread', 'worker', 'worker, thread'])
  expect(told['primary']!.dir).toBeDefined()
  expect(new Set(dirsOf(told)).size).toBe(1)
})

test('nothing is shared with workers when an option of the main process may have a value', async () => {
  const { primary, 'primary, thread': thread, ...workers } = await answers(['--no-warnings', 'options.cjs'], { WORKER_OPTIONS: '[]' })
  expect(primary!.dir).toBeDefined()
  expect(thread!.dir).toBe(primary!.dir)
  expect(Object.keys(workers)).toHaveLength(2)
  expectUnclear(workers, 'names no script')
})

test('two programs of one file are two apps, also from one starter', async () => {
  const [one, two] = await Promise.all([answers(['one.cjs']), answers(['one.cjs'])])
  const started = await answers(['starter.cjs'])
  expect(Object.keys(started)).toEqual(['first', 'second'])
  const dirs = [one['primary']!.dir, two['primary']!.dir, ...dirsOf(started)]
  expect(dirs).not.toContain(undefined)
  expect(new Set(dirs).size).toBe(4)
})

test('a manager that goes from one app to the next shares nothing between them', async () => {
  const told = await answers(['index.cjs'], {}, 'moving')
  expect(Object.keys(told)).toEqual(['a', 'a, thread', 'b', 'b, thread'])
  const [a, aThread, b, bThread] = dirsOf(told)
  expect(a).toBeDefined()
  expect(b).toBeDefined()
  expect([aThread, bThread]).toEqual([a, b])
  expect(a).not.toBe(b)
})

test.each(['main.js', 'main'])('a manager that has moved to an app with a file of its name is not that app: %s', async (name) => {
  const dir = 'app/node_modules/wanders'
  const told = await answers([name], { PWD: join(root, dir), WORKER: name }, dir)
  expect(Object.keys(told)).toEqual(['a', 'a, thread', 'b', 'b, thread'])
  expectUnclear(told, 'may have started as')
})

test.each([
  ['without PWD, as in a container', ['one.cjs'], undefined],
  ['with the PWD of its directory', ['one.cjs'], 'app'],
  ['with it and no extension', ['plain'], 'app'],
  ['with an outdated PWD that has no such file', ['one.cjs'], 'moving'],
  ['with an outdated PWD that is no more', ['one.cjs'], 'gone'],
])('a cluster started with a relative script shares: %s', async (_name, args, pwd) => {
  const told = await answers(args, pwd === undefined ? {} : { PWD: join(root, pwd) })
  expect(Object.keys(told)).toEqual(['primary', 'primary, thread', 'worker', 'worker, thread'])
  expect(told['primary']!.dir).toBeDefined()
  expect(new Set(dirsOf(told)).size).toBe(1)
})

test('workers that start after the link to the release has moved are apart from the others', async () => {
  await symlink('1', join(root, 'releases/current'))
  const told = await answers(['../releases/current/index.cjs'])
  expect(Object.keys(told)).toEqual(['primary', 'primary, thread', 'old', 'old, thread', 'new', 'new, thread'])
  const [primary, primaryThread, old, oldThread, next, nextThread] = dirsOf(told)
  expect(primary).toBeDefined()
  expect([primaryThread, old, oldThread]).toEqual([primary, primary, primary])
  expect(next).toBeDefined()
  expect(nextThread).toBe(next)
  expect(next).not.toBe(primary)
})

test('where others may replace the directory, only a host that goes by descriptors shares', async () => {
  await chmod(base, 0o777)
  try {
    expectUnclear(await answers(['one.cjs']), 'another user could replace')
    const told = await answers(['one.cjs'], { BY_DESCRIPTOR: '1' })
    if (process.platform !== 'linux')
      return expectUnclear(told, 'another user could replace')
    expect(Object.keys(told)).toHaveLength(4)
    expect(dirsOf(told)).not.toContain(undefined)
    expect(new Set(dirsOf(told)).size).toBe(1)
  } finally {
    await chmod(base, 0o755)
  }
})

test('nothing is shared when a worker is of another package', async () => {
  const told = await answers(['other/primary.cjs'])
  expect(Object.keys(told)).toHaveLength(2)
  expectUnclear(told, 'may be of two apps')
})

test('nothing is shared under a process manager with one wrapper file', async () => {
  const told = await answers(['node_modules/manager/main.cjs'], {
    APPS: JSON.stringify([{ LABEL: 'a' }, { LABEL: 'b' }]),
  })
  expect(Object.keys(told)).toHaveLength(4)
  expectUnclear(told, 'may be of two apps')
})

const PM2_APP = { unique_id: '1', name: 'web', namespace: 'default', pm_exec_path: '/srv/a.js' }

test('under PM2 an app is known by what PM2 started it with', async () => {
  const odd = '--dir "$HOME"\n; x'
  const envs: Record<string, string> = {
    'a': JSON.stringify(PM2_APP),
    'a again': JSON.stringify({ ...PM2_APP, pm_id: 7 }),
    'id': JSON.stringify({ ...PM2_APP, unique_id: '2' }),
    'name': JSON.stringify({ ...PM2_APP, name: odd }),
    'namespace': JSON.stringify({ ...PM2_APP, namespace: 'other' }),
    'path': JSON.stringify({ ...PM2_APP, pm_exec_path: '/srv/b.js' }),
    'no path': JSON.stringify({ ...PM2_APP, pm_exec_path: undefined }),
    'no JSON': '{',
  }
  const told = await answers(['node_modules/manager/main.cjs'], {
    TITLE: 'PM2',
    // The app's own variables say nothing: anybody can set them.
    APPS: JSON.stringify(Object.entries(envs).map(([LABEL, pm2_env]) => ({ LABEL, pm2_env, unique_id: 'same', name: 'same' }))),
  })
  const dir = (label: string): string | undefined => {
    expect(told[`${label}, thread`]!.dir).toBe(told[label]!.dir)
    return told[label]!.dir
  }
  expect(dir('a')).toBeDefined()
  expect(dir('a again')).toBe(dir('a'))
  expect(new Set(['a', 'id', 'name', 'namespace', 'path'].map(dir)).size).toBe(5)
  const { 'no path': noPath, 'no JSON': noJson, 'no JSON, thread': inThread } = told
  expectUnclear({ noPath, noJson, inThread } as Answers, 'which app')
})

test.each([
  ['', {}],
  [', also as if under PM2', { pm2_env: JSON.stringify(PM2_APP) }],
])('nothing is shared by what another program than Node started%s', async (_name, env) => {
  const told = await answers(['shell.cjs'], { NODE: process.execPath, ...env })
  expect(Object.keys(told)).toEqual(['one', 'one, thread', 'two', 'two, thread'])
  expectUnclear(told, 'another program')
})

test('nothing is shared by scripts that a worker starts with its variable', async () => {
  const told = await answers(['passes-on.cjs'])
  expect(Object.keys(told)).toEqual(['jobs', 'jobs, thread', 'mailer', 'mailer, thread'])
  expectUnclear(told, 'is a worker itself')
})

test('nothing is shared without a main script', async () => {
  const thread = `new (require('node:worker_threads').Worker)("require('../ask.cjs')('thread')", { eval: true })`
  const told = await answers(['-e', `require('../ask.cjs')('main'); ${thread}`])
  expect(Object.keys(told)).toEqual(['main', 'thread'])
  expectUnclear(told, 'no main script')
})

test('nothing is shared with the workers of a process that changed its title', async () => {
  const { primary, ...workers } = await answers(['title.cjs'])
  // It knows itself.
  expect(primary!.answer).toBe('ready')
  expect(Object.keys(workers)).toHaveLength(2)
  expectUnclear(workers, 'names no script')
})

test('nothing is shared by a worker that has left its main process', async () => {
  expectUnclear(await answers(['left.cjs']), 'is gone')
})
