/**
 * Which programs share a backend and what they feel of each other, with whole
 * programs: threads, cluster workers and process managers.
 */

import { existsSync } from 'node:fs'
import { readFile, readdir, rm, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import process from 'node:process'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import type { App, Member, Traffic } from './apps.js'
import { Stage } from './apps.js'

let stage: Stage

// A busy machine may need long for this many starts.
vi.setConfig({ testTimeout: 60_000, hookTimeout: 30_000 })

beforeEach(async () => {
  stage = await Stage.open()
  await stage.write({ 'app/package.json': '{}', 'app/main.mjs': 'import MEMBER' })
})

afterEach(async ({ task }) => {
  if (task.result?.state === 'fail')
    console.error(stage.stderr.slice(-10_000))
  await stage.close()
})

const COUNTER = { id: 'counter', code: 'let n = 0; export const count = () => ++n' }

/**
 * All at the same time.
 * @param members
 */
function joinAll(members: Member[]): Promise<number[]> {
  return Promise.all(members.map((member) => member.do((m) => m.join())))
}

async function count(member: Member): Promise<number> {
  return member.do((m) => m.call('count'))
}

async function prepare(member: Member, options: { id: string, code: string } = COUNTER): Promise<void> {
  await member.do((m, given) => m.prepare(given), options)
}

function same(values: unknown[]): void {
  expect(new Set(values).size).toBe(1)
}

/**
 * Until each has had this many more answers.
 * @param members
 * @param more
 */
async function goesOn(members: Member[], more = 10): Promise<void> {
  await Promise.all(members.map((member) => member.do(async (m, n) => {
    const { values } = m.kept.traffic
    const until = values.length + n
    while (values.length < until && m.kept.traffic.failures.length === 0) {
      await new Promise<void>((resolve) => {
        setImmediate(resolve)
      })
    }
  }, more)))
}

async function startTraffic(members: Member[]): Promise<void> {
  await Promise.all(members.map((member) => member.do((m) => m.traffic())))
  await goesOn(members)
}

async function endTraffic(member: Member): Promise<Traffic> {
  const traffic = await member.do((m) => m.quiet())
  expect(traffic.failures).toEqual([])
  return traffic
}

describe('one app', () => {
  test.each(['thread', 'fork'] as const)('of four members shares one backend and its warm copies: %s', async (kind) => {
    const app = stage.app('app/main.mjs')
    const members = await app.start(kind, 'a', 'b', 'c', 'd')
    expect(new Set(members.map(({ pid }) => pid)).size).toBe(kind === 'fork' ? 4 : 1)
    const pids = await joinAll(members)
    same([...pids, (await app.oneBackend()).sandbox])
    const counts: number[] = []
    for (const member of members) {
      await prepare(member)
      counts.push(await count(member))
    }
    expect(counts).toEqual([1, 2, 3, 4])
    expect(await members[0]!.do(async (m) => (await m.sandbox.stats()).warmInstances)).toBe(1)
  })

  test('is a primary and a worker from two files of one package', async () => {
    await stage.write({
      'app/primary.mjs': `
        import cluster from 'node:cluster'
        cluster.setupPrimary({ exec: import.meta.dirname + '/src/worker.mjs' })
        await import(MEMBER)
      `,
      'app/src/worker.mjs': 'import MEMBER',
    })
    const app = stage.app('app/primary.mjs')
    const members = [await app.member('main'), ...await app.start('fork', 'a', 'b')]
    same([...await joinAll(members), (await app.oneBackend()).sandbox])
    for (const [index, member] of members.entries()) {
      await prepare(member)
      expect(await count(member)).toBe(index + 1)
    }
  })

  test('uses warm copies that keep a Response with every member', async () => {
    const app = stage.app('app/main.mjs')
    const answers: unknown[] = []
    for (const member of await app.start('fork', 'a', 'b')) {
      answers.push(await member.do(async (m) => {
        await m.join()
        await m.prepare({
          id: 'web',
          code: `
            let n = 0
            const before = []
            export default async (request) => {
              before.push(request)
              const all = await Promise.all(before.map((one) => one.headers.get('from')))
              return new Response(kept.headers.get('x') + ' ' + await request.text(), { headers: { n: String(++n), all: all.join() } })
            }
          `,
          globals: { kept: { kind: 'data', value: new Response(null, { headers: { x: 'kept' } }) } },
        })
        const response: Response = await m.call('default', new Request('http://a/', { method: 'POST', body: `of ${m.label}`, headers: { from: m.label } }))
        return [response instanceof Response, await response.text(), response.headers.get('n'), response.headers.get('all')]
      }))
    }
    // The second one meets the copy, and the request, of the first.
    expect(answers).toEqual([
      [true, 'kept of a', '1', 'a'],
      [true, 'kept of b', '2', 'a,b'],
    ])
  })
})

describe('two apps', () => {
  /**
   * Each app has one backend that all its members use, and no other does.
   * @param apps
   */
  async function expectApart(apps: Member[][]): Promise<void> {
    // All members of all apps start at once.
    const pids = await Promise.all(apps.map(joinAll))
    for (const one of pids)
      same(one)
    expect(new Set(pids.flat()).size).toBe(apps.length)
    for (const members of apps) {
      for (const [index, member] of members.entries()) {
        await prepare(member)
        // Its copies have only seen its own calls.
        expect(await count(member)).toBe(index + 1)
      }
    }
  }

  test.each(['thread', 'fork'] as const)('of one file, started at once, never share: %s', async (kind) => {
    const apps = [stage.app('app/main.mjs'), stage.app('app/main.mjs')]
    await expectApart(await Promise.all(apps.map((app) => app.start(kind, 'a', 'b'))))
    const backends = await Promise.all(apps.map((app) => app.oneBackend()))
    expect(new Set(backends.flatMap(({ supervisor, sandbox }) => [supervisor, sandbox])).size).toBe(4)
  })

  // As ProcessContainer.js of PM2 does it.
  const WRAPPER = `
    import process from 'node:process'
    if (process.env.pm2_env !== undefined) {
      Object.assign(process.env, JSON.parse(process.env.pm2_env))
      delete process.env.pm2_env
    }
    await import(process.env.pm_exec_path)
  `

  async function manager(): Promise<App> {
    await stage.write({
      'app/node_modules/manager/package.json': '{}',
      'app/node_modules/manager/main.mjs': `
        import cluster from 'node:cluster'
        if (process.env.TITLE !== undefined)
          process.title = process.env.TITLE
        cluster.setupPrimary({ exec: import.meta.dirname + '/wrapper.mjs' })
        await import(MEMBER)
      `,
      'app/node_modules/manager/wrapper.mjs': WRAPPER,
    })
    return stage.app('app/node_modules/manager/main.mjs')
  }

  test('of one file under PM2 never share, also with one name, and the workers of each do', async () => {
    const app = await manager()
    const main = await app.member('main')
    const apps = [
      { unique_id: '1', name: 'web', namespace: 'default', labels: ['a1', 'a2'] },
      { unique_id: '2', name: 'web', namespace: 'default', labels: ['b1', 'b2'] },
      { unique_id: '3', name: 'other', namespace: 'default', labels: ['c1'] },
    ]
    await main.do((m, [all, script]) => {
      // PM2 has a title of its own.
      m.process.title = 'PM2'
      for (const { labels, ...known } of all) {
        for (const label of labels)
          m.fork(label, { pm2_env: JSON.stringify({ ...known, LABEL: label, pm_exec_path: script }) })
      }
    }, [apps, join(stage.root, 'app/main.mjs')] as const)
    await expectApart(await Promise.all(apps.map(({ labels }) => Promise.all(labels.map((label) => app.member(label))))))
    await vi.waitFor(() => expect(app.natives()).toHaveLength(6), { timeout: 5_000, interval: 10 })
  })

  test('under any other manager with one wrapper file never share', async () => {
    const app = await manager()
    const main = await app.member('main')
    await main.do((m, script) => {
      for (const label of ['a', 'b'])
        m.fork(label, { pm_exec_path: script })
    }, join(stage.root, 'app/main.mjs'))
    await expectApart([[await app.member('a')], [await app.member('b')]])
  })
})

test('a rolling restart runs two versions of one id side by side, and no call fails', async () => {
  const version = (name: string): typeof COUNTER => ({ id: 'app', code: `let n = 0; export const count = () => ['${name}', ++n]` })
  const app = stage.app('app/main.mjs')
  const values: Record<string, string[]> = {}
  const pids: number[] = []
  const serve = async (member: Member, name: string): Promise<void> => {
    pids.push(...await joinAll([member]))
    await prepare(member, version(name))
    await startTraffic([member])
  }
  const finish = async (member: Member): Promise<void> => {
    values[member.label] = [...new Set((await endTraffic(member)).values.map((value) => (value as [string])[0]))]
  }
  const old = await app.start('fork', 'old1', 'old2')
  await Promise.all(old.map((member) => serve(member, 'v1')))
  const next: Member[] = []
  for (const [index, member] of old.entries()) {
    const [started] = await app.start('fork', `new${index + 1}`) as [Member]
    await serve(started, 'v2')
    next.push(started)
    const left = old.slice(index + 1)
    // Both versions answer now.
    await goesOn([...next, member, ...left])
    await finish(member)
    await member.do((m, whole) => whole ? m.leave() : m.prefix.dispose(), index === 0)
    await goesOn([...next, ...left])
    await member.exit()
    await goesOn([...next, ...left])
  }
  for (const member of next)
    await finish(member)
  expect(values).toEqual({ old1: ['v1'], old2: ['v1'], new1: ['v2'], new2: ['v2'] })
  same([...pids, (await app.oneBackend()).sandbox])
  // The copies of the new version have outlived the old one.
  expect((await next[0]!.do((m) => m.call('count')))[1]).toBeGreaterThan(1)
})

test('host functions, streams and waitUntil work of one prepared code go to who called', async () => {
  const ROUNDS = 5
  const CALLS = 4
  // More than the 256 KiB that are sent before the first credit, in chunks.
  const FILL = { chunk: 100_000, chunks: 6 }
  const app = stage.app('app/main.mjs')
  const members = await app.start('fork', 'a', 'b')
  for (const member of members) {
    await member.do(async (m, { all, fill }) => {
      // More than wait at once, whatever the number of cores.
      await m.join({ maxConcurrentRuns: 8 })
      const kept = Object.assign(m.kept, { asked: [] as string[], given: [] as string[], chunks: [] as string[], later: [] as string[], all })
      // The text, then so much of the member's label that it has to be streamed.
      kept.streamOf = (text: string) => {
        let left = fill.chunks
        return new ReadableStream({
          start(controller) {
            controller.enqueue(new TextEncoder().encode(`${text}|`))
          },
          pull(controller) {
            if (left-- === 0)
              controller.close()
            else
              controller.enqueue(new TextEncoder().encode(m.label.repeat(fill.chunk)))
          },
        })
      }
      const answers = (list: string[]) => (body: string): string => {
        list.push(body)
        return m.label
      }
      await m.prepare({
        id: 'home',
        code: `
          import { waitUntil } from 'iso4:runtime'
          const inside = []
          const read = async (streamed) => {
            const [text, fill] = (await streamed.text()).split('|')
            if (fill !== text[0].repeat(${fill.chunk * fill.chunks}))
              throw new Error('not the whole body of ' + text)
            return text
          }
          export default async (request) => {
            const body = await read(request)
            inside.push(body)
            const who = [await ask(body)]
            const beside = [...new Set(inside.map((one) => one[0]))].sort().join()
            who.push(await read(await give(body)))
            waitUntil((async () => { await later(body + ' ' + await chunk(body)) })())
            async function* parts() {
              for (let i = 0; i < 3; i++)
                yield await chunk(body) + ' '
              inside.splice(inside.indexOf(body), 1)
            }
            return new Response(parts(), { headers: { who: who.join(), beside } })
          }
        `,
        globals: {
          ask: async (body: string) => {
            kept.asked.push(body)
            kept.arrived()
            await kept.gate
            return m.label
          },
          give: (body: string) => {
            kept.given.push(body)
            return new Response(kept.streamOf(m.label))
          },
          chunk: answers(kept.chunks),
          later: answers(kept.later),
        },
      })
    }, { all: ROUNDS * CALLS, fill: FILL })
  }
  let mixed = 0
  for (let round = 0; round < ROUNDS; round++) {
    for (const member of members) {
      await member.do(({ kept }) => {
        kept.results = []
        kept.gate = new Promise((open) => {
          kept.open = open
        })
      })
    }
    // In turn, each once the one before waits in its host function: a copy that
    // waits takes the next call too.
    for (let i = 0; i < CALLS; i++) {
      for (const member of members) {
        await member.do((m, text) => new Promise<void>((resolve) => {
          m.kept.arrived = resolve
          const body = m.kept.streamOf(text)
          const answer = async (): Promise<unknown> => {
            const response: Response = await m.call('default', new Request('http://a/', { method: 'POST', body, duplex: 'half' } as object))
            return [response.headers.get('who'), response.headers.get('beside'), await response.text()]
          }
          m.kept.results.push(answer())
        }), `${member.label} ${round} ${i}`)
      }
    }
    await Promise.all(members.map((member) => member.do((m) => m.kept.open())))
    for (const member of members) {
      const { label } = member
      const results = await member.do((m) => Promise.all(m.kept.results as [string, string, string][]))
      expect(results.map(([who, , text]) => [who, text])).toEqual(Array.from({ length: CALLS }, () => [`${label},${label}`, `${label} `.repeat(3)]))
      mixed += results.filter(([, beside]) => beside === 'a,b').length
    }
  }
  // Calls of both were in one warm copy at the same time.
  expect(mixed).toBeGreaterThan(0)
  for (const member of members) {
    const { label } = member
    const bodies = Array.from({ length: ROUNDS * CALLS }, (_, i) => `${label} ${Math.floor(i / CALLS)} ${i % CALLS}`)
    // The work after the results, too.
    const { asked, given, chunks, later } = await member.do(async ({ kept: { asked, given, chunks, later, all } }) => {
      while (later.length < all) {
        await new Promise((resolve) => {
          setImmediate(resolve)
        })
      }
      return { asked, given, chunks, later }
    })
    expect(asked.sort()).toEqual(bodies)
    expect(given.sort()).toEqual(bodies)
    expect(chunks.sort()).toEqual(bodies.flatMap((body) => [body, body, body, body]))
    expect(later.sort()).toEqual(bodies.map((body) => `${body} ${label}`))
  }
})

describe('leaving', () => {
  test('the first member leaves, again and again, and the other one goes on', async () => {
    const app = stage.app('app/main.mjs')
    let [first, second] = await app.start('fork', 'a', 'b') as [Member, Member]
    await joinAll([first])
    await prepare(first)
    await startTraffic([first])
    const { supervisor, sandbox } = await app.oneBackend()
    for (let round = 0; round < 25; round++) {
      expect(await joinAll([second])).toEqual([sandbox])
      await prepare(second)
      await startTraffic([second])
      await endTraffic(first)
      await first.do((m) => m.leave())
      await goesOn([second]);
      [first, second] = [second, first]
    }
    expect(await app.oneBackend()).toEqual({ supervisor, sandbox })
    await endTraffic(first)
    await first.do((m) => m.leave())
    await stage.nothingLeft()
  })

  test('a member is killed in the middle of its runs, and the others go on', async () => {
    const app = stage.app('app/main.mjs')
    const [stays] = await app.start('fork', 'stays') as [Member]
    await joinAll([stays])
    await prepare(stays)
    await startTraffic([stays])
    const backend = await app.oneBackend()
    for (let round = 0; round < 10; round++) {
      const [victim] = await app.start('fork', `victim${round}`) as [Member]
      // More than run at once, whatever the number of cores.
      expect(await victim.do((m) => m.join({ maxConcurrentRuns: 8 }))).toBe(backend.sandbox)
      await victim.do(async (m, counter) => {
        await m.prepare(counter)
        m.traffic()
        const own = await m.sandbox.prepare({ id: 'own', code: 'export const wait = () => hold()', globals: { hold: () => {} } })
        // Some wait for the host, and one computes for a while.
        const started = Array.from({ length: 4 }, () => Promise.withResolvers<void>())
        for (const [i, { resolve }] of started.entries()) {
          const hold = (): Promise<void> => {
            resolve()
            return new Promise(() => {})
          }
          if (i < 3)
            own.call({ export: 'wait', globals: { hold } })
          else
            m.sandbox.run({ code: 'hold(); for (;;);', globals: { hold }, limits: { cpuTimeMs: 100 } })
        }
        await Promise.all(started.map(({ promise }) => promise))
      }, COUNTER)
      await victim.kill()
      await goesOn([stays])
      // Its runs have ended, and its own prepared code is gone with it.
      await vi.waitFor(async () => {
        expect(await stays.do(async (m) => Object.keys((await m.sandbox.stats()).prefixes))).toEqual(['counter'])
      }, { timeout: 5_000, interval: 10 })
    }
    expect(await app.oneBackend()).toEqual(backend)
    await endTraffic(stays)
    await stays.do((m) => m.leave())
    await stage.nothingLeft()
  })

  test.each(['is killed', 'leaves'] as const)('a run that computes ends when its member %s', async (how) => {
    const app = stage.app('app/main.mjs')
    const [stays, victim] = await app.start('fork', 'stays', 'victim') as [Member, Member]
    await joinAll([stays, victim])
    await prepare(stays)
    await victim.do(async (m) => {
      await m.prepare({ id: 'loop', code: 'export const loop = () => { started(); for (;;); }', globals: { started: () => {} } })
      await new Promise<void>((started) => {
        m.prefix.call({ export: 'loop', globals: { started }, limits: { cpuTimeMs: 40_000, wallTimeMs: 40_000 } }).catch(() => {})
      })
    })
    const busy = (): Promise<unknown> => stays.do(async (m) => (await m.sandbox.stats()).prefixes)
    expect(await busy()).toHaveProperty('loop', { idle: 0, busy: 1 })
    if (how === 'leaves')
      await victim.do((m) => m.leave())
    else
      await victim.kill()
    await vi.waitFor(async () => expect(await busy()).not.toHaveProperty('loop'), { timeout: 5_000, interval: 20 })
  })

  test('all start at once, and all leave at once', async () => {
    const app = stage.app('app/main.mjs')
    const members = await app.start('fork', 'a', 'b', 'c', 'd')
    const seen = new Set<number>()
    for (let round = 0; round < 20; round++) {
      const pids = await joinAll(members)
      same([...pids, (await app.oneBackend()).sandbox])
      seen.add(pids[0]!)
      await Promise.all(members.map(async (member) => {
        await prepare(member)
        await count(member)
        await member.do((m) => m.leave())
      }))
      await stage.nothingLeft()
    }
    expect(seen.size).toBe(20)
  })

  test('one joins while the last one leaves, and has a backend that works', async () => {
    const app = stage.app('app/main.mjs')
    let [last, next] = await app.start('fork', 'a', 'b') as [Member, Member]
    let [pid] = await joinAll([last])
    const met = { old: 0, new: 0 }
    for (let round = 0; round < 60; round++) {
      // Spread over the few milliseconds that joining takes.
      const [, joined] = await Promise.all([
        last.do((m, ms) => {
          const until = performance.now() + ms
          while (performance.now() < until);
          return m.leave()
        }, round % 20),
        next.do((m) => m.join()),
      ])
      met[joined === pid ? 'old' : 'new']++
      pid = joined
      await prepare(next)
      // More if its process still held the copy of the one that left.
      expect(await count(next)).toBeGreaterThan(0)
      expect((await app.oneBackend()).sandbox).toBe(pid);
      [last, next] = [next, last]
    }
    // Neither outcome may be missing, or this test has not met the moment.
    expect(met.old).toBeGreaterThan(0)
    expect(met.new).toBeGreaterThan(0)
    await last.do((m) => m.leave())
    await stage.nothingLeft()
  })

  test('the supervisor is killed while members join and leave, and no call fails', async () => {
    const app = stage.app('app/main.mjs')
    const [stays, ...others] = await app.start('fork', 'stays', 'a', 'b', 'c') as [Member, ...Member[]]
    await joinAll([stays])
    await prepare(stays)
    await startTraffic([stays])
    const { sandbox } = await app.oneBackend()
    for (const member of others) {
      await member.do((m, counter) => {
        const churn = { on: true, rounds: 0, pids: [] as number[], failures: [] as string[], over: undefined as Promise<void> | undefined }
        m.kept.churn = churn
        churn.over = (async () => {
          while (churn.on) {
            try {
              churn.pids.push(await m.join())
              await m.prepare(counter)
              await m.call('count')
              await m.leave()
            } catch (error) {
              churn.failures.push(String(error))
            }
            churn.rounds++
          }
        })()
      }, COUNTER)
    }
    const rounds = (): Promise<number[]> => Promise.all(others.map((member) => member.do((m) => m.kept.churn.rounds)))
    let last: number | undefined
    for (let round = 0; round < 15; round++) {
      const backend = await app.oneBackend()
      expect(backend.sandbox).toBe(sandbox)
      expect(backend.supervisor).not.toBe(last)
      last = backend.supervisor
      const before = await rounds()
      process.kill(last, 'SIGKILL')
      await goesOn([stays])
      // Each has joined and left since then.
      await vi.waitFor(async () => {
        expect((await rounds()).every((n, i) => n >= before[i]! + 2)).toBe(true)
      }, { timeout: 10_000, interval: 5 })
    }
    for (const member of others) {
      const { pids, failures } = await member.do(async (m) => {
        m.kept.churn.on = false
        await m.kept.churn.over
        return m.kept.churn
      })
      expect(failures).toEqual([])
      // Under strace a later supervisor names the program itself (scripts/check-child-syscalls.sh).
      if (process.env['ISO4_TRACED'] === undefined)
        same([...pids, sandbox])
    }
    expect((await app.oneBackend()).sandbox).toBe(sandbox)
    await endTraffic(stays)
    await stays.do((m) => m.leave())
    await stage.nothingLeft()
  })

  test.each([0, 2_000])('who joins the next supervisor first and leaves at once does not end the process of another one that comes back %d ms later', async (later) => {
    const app = stage.app('app/main.mjs')
    const [stays, visits] = await app.start('fork', 'stays', 'visits') as [Member, Member]
    const [pid] = await joinAll([stays])
    await prepare(stays)
    await count(stays)
    const { supervisor } = await app.oneBackend()
    const [killed, joined] = ['killed', 'joined'].map((name) => join(stage.root, name)) as [string, string]
    // `stays` is held up, as by a long computation, until the other has joined.
    const ran = stays.do(async (m, [old, killed, joined, later]) => {
      const { existsSync, writeFileSync } = m.fs
      const gate = Promise.withResolvers<void>()
      const result = await new Promise<any>((resolve, reject) => {
        const running = m.sandbox.run({
          code: 'await hold(); export default 1',
          globals: {
            hold: () => {
              m.process.kill(old, 'SIGKILL')
              writeFileSync(killed, '')
              while (!existsSync(joined));
              for (const until = Date.now() + later; Date.now() < until;);
              return gate.promise
            },
          },
        })
        running.then(resolve, reject)
        m.kept.open = gate.resolve
      })
      return result.ok || result.error.message
    }, [supervisor, killed, joined, later] as const)
    await visits.do(async (m, [killed, joined]) => {
      const { existsSync, writeFileSync } = m.fs
      while (!existsSync(killed));
      await m.join()
      writeFileSync(joined, '')
      await m.leave()
    }, [killed, joined] as const)
    await stays.do((m) => m.kept.open())
    expect(await ran).toBe(true)
    expect(await stays.do((m) => m.call('count'))).toBe(2)
    expect((await app.oneBackend()).sandbox).toBe(pid)
  })

  test('a member of another version comes while no supervisor is there: it fails, and the others lose nothing', async () => {
    const app = stage.app('app/main.mjs')
    const [stays, other] = await app.start('fork', 'stays', 'other') as [Member, Member]
    const [pid] = await joinAll([stays])
    await prepare(stays)
    await count(stays)
    const { supervisor } = await app.oneBackend()
    const [killed, go] = ['killed', 'go'].map((name) => join(stage.root, name)) as [string, string]
    const ran = stays.do(async (m, [old, killed, go]) => {
      const { existsSync, writeFileSync } = m.fs
      const result = await m.sandbox.run({
        code: 'await hold(); export default 1',
        globals: {
          hold: () => {
            m.process.kill(old, 'SIGKILL')
            writeFileSync(killed, '')
            while (!existsSync(go));
          },
        },
      })
      return result.ok || result.error.message
    }, [supervisor, killed, go] as const)
    await vi.waitFor(() => expect(existsSync(killed)).toBe(true), { timeout: 10_000, interval: 5 })
    // As another version leaves it: only its first line is known.
    const [dir] = await readdir(stage.base)
    const settings = join(stage.base, dir!, 'settings')
    const ours = await readFile(settings, 'utf8')
    await rm(settings)
    await writeFile(settings, ours.replace(/^.*\n/, '9.9.9\n'))
    const error = await other.do(async (m) => m.join().then(() => undefined, ({ code, message }) => ({ code, message })))
    expect(error).toMatchObject({ code: 'ERR_VERSION_MISMATCH', message: expect.stringContaining('9.9.9') })
    await rm(settings)
    await writeFile(settings, ours)
    await writeFile(go, '')
    expect(await ran).toBe(true)
    expect(await stays.do((m) => m.call('count'))).toBe(2)
    expect((await app.oneBackend()).sandbox).toBe(pid)
  })

  test.each([
    ['fork', 'is killed'],
    ['fork', 'exits'],
    ['thread', 'is killed'],
    ['thread', 'exits'],
  ] as const)('the main process of members (%s) %s in the middle of runs, and all ends', async (kind, how) => {
    for (let round = 0; round < 5; round++) {
      const app = stage.app('app/main.mjs')
      const members = await app.start(kind, 'a', 'b')
      same(await joinAll(members))
      for (const member of members)
        await prepare(member)
      await startTraffic(members)
      const main = await app.member('main')
      await (how === 'exits' ? main.exit() : main.kill())
      await Promise.all([app.closed, ...members.map(({ gone }) => gone)])
      await stage.nothingLeft()
    }
  })
})

test('a member that floods does not hold up another', async () => {
  const FLOOD = 400
  const app = stage.app('app/main.mjs')
  const [floods, calls] = await app.start('fork', 'floods', 'calls') as [Member, Member]
  const BURN = { id: 'burn', code: 'export const burn = (n) => { let x = 0; for (let i = 0; i < n; i++) x = (x + i) | 0; return x }' }
  // All its runs go to the process, none waits in its own host.
  const pid = await floods.do((m, n) => m.join({ maxConcurrentRuns: n }), FLOOD)
  expect(await joinAll([calls])).toEqual([pid])
  for (const member of [floods, calls]) {
    await prepare(member, BURN)
    await member.do((m) => m.call('burn', 1))
  }
  await floods.do((m, n) => {
    m.kept.waits = []
    m.kept.refused = []
    const from = performance.now()
    m.kept.all = Promise.all(Array.from({ length: n }, async () => {
      try {
        await m.call('burn', 2e7)
        m.kept.waits.push(performance.now() - from)
      } catch (error) {
        m.kept.refused.push((error as { code: string }).code)
      }
    }))
  }, FLOOD)
  const done = (): Promise<number> => floods.do((m) => m.kept.waits.length)
  const waits: number[] = []
  const meanwhile: number[] = []
  for (let i = 0; i < 10; i++) {
    const before = await done()
    waits.push(await calls.do(async (m) => {
      const from = performance.now()
      await m.call('burn', 1)
      return performance.now() - from
    }))
    meanwhile.push(await done() - before)
  }
  const left = await floods.do((m, n) => n - m.kept.waits.length - m.kept.refused.length, FLOOD)
  const floodWaits = await floods.do(async (m) => {
    await m.kept.all
    return m.kept.waits as number[]
  })
  // Who floods may be refused some when its own ones wait too long, but nobody else.
  const refused = await floods.do((m) => m.kept.refused as string[])
  expect(new Set(refused).difference(new Set(['ERR_CAPACITY_CPU'])).size).toBe(0)
  expect(refused.length).toBeLessThan(FLOOD / 4)
  const middle = (values: number[]): number => values.toSorted((a, b) => a - b)[values.length >> 1]!
  const told = `waits ${waits.map(Math.round)}, runs of the other meanwhile ${meanwhile}, left ${left}, its middle wait ${Math.round(middle(floodWaits))}`
  // In one line for all, the first call would have come after the whole flood.
  expect(left, told).toBeGreaterThan(FLOOD / 4)
  expect(middle(meanwhile), told).toBeLessThan(FLOOD / 10)
  expect(middle(waits), told).toBeLessThan(middle(floodWaits))
})

test.each([
  ['memoryBudgetMb', 300, 512],
  ['hostReserveMb', 64, 0],
  ['binaryPath', undefined, '/bin/sh'],
] as const)('another %s in another process is an error that names both, and the running one goes on', async (name, running, wanted) => {
  const app = stage.app('app/main.mjs')
  const [first, second] = await app.start('fork', 'a', 'b') as [Member, Member]
  const pid = await first.do((m, options) => m.join(options), { [name]: running })
  await prepare(first)
  await startTraffic([first])
  const backend = await app.oneBackend()
  const error = await second.do((m, options) => m.join(options), { [name]: wanted }).catch((reason: unknown) => reason as Error)
  expect(error).toMatchObject({ name: 'TypeError' })
  expect((error as Error).message).toContain(`${name} is ${wanted},`)
  expect((error as Error).message).toMatch(running === undefined ? /runs with \/.*\/iso4-v8\./ : `runs with ${running}.`)
  await goesOn([first])
  // Without the setting it joins.
  expect(await joinAll([second])).toEqual([pid])
  await endTraffic(first)
  expect(await app.oneBackend()).toEqual(backend)
})
