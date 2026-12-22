/**
 * End-to-end tests for `Request`/`Response`/`Headers` crossing the boundary.
 *
 * These run against the real Rust binary, so they are the only place the two
 * copies of the wire format (`crates/core/src/webcodec.rs` and
 * `src/web-codec.ts`) are checked against each other. Unit tests on either side
 * can agree with themselves and still be incompatible.
 */

import { afterAll, beforeAll, describe, expect, test } from 'vitest'

import { createSandbox } from '../src/index'
import type { Sandbox } from '../src/index'

let sandbox: Sandbox

beforeAll(async () => {
  sandbox = await createSandbox({})
}, 30_000)

afterAll(async () => {
  await sandbox?.dispose?.()
})

/**
 * Run `code` and return the `default` export, failing loudly on error.
 * @param code sandbox module source
 * @param globals optional host globals for the run
 */
async function run(code: string, globals?: Record<string, unknown>): Promise<unknown> {
  const result = await sandbox.run(
    globals === undefined ? { code } : { code, globals: globals as never },
  )
  if (!result.ok)
    throw new Error(`${result.error.code}: ${result.error.message}`)
  return result.exports.default
}

test.each([
  ['Response', new Response('hello'), 'new Response(\'hello\')'],
  ['Request', new Request('https://example.com/'), 'new Request(\'https://example.com/\')'],
  ['Headers', new Headers({ 'x-custom': 'v' }), 'new Headers({ \'x-custom\': \'v\' })'],
] as const)('a host %s enumerates and stringifies like a guest instance', async (_name, hostValue, expression) => {
  const value = await run(
    `
      const describe = value => ({ keys: Object.keys(value), json: JSON.stringify(value) })
      const flags = Object.values(Object.getOwnPropertyDescriptors(globalThis.input))
        .map(({ writable, enumerable, configurable }) => ({ writable, enumerable, configurable }))
      export default { hydrated: describe(globalThis.input), constructed: describe(${expression}), flags }
    `,
    { input: { kind: 'data', value: hostValue } },
  ) as { flags: unknown[] }
  const expected = { keys: [], json: '{}' }
  expect(value.flags.length).toBeGreaterThan(0)
  expect(value).toEqual({
    hydrated: expected,
    constructed: expected,
    flags: value.flags.map(() => ({ writable: true, enumerable: false, configurable: true })),
  })
})

test('TextDecoder replaces a valid UTF-8 prefix before a bad byte or end of input', async () => {
  const value = await run(`
    const decoder = new TextDecoder()
    export default [
      [0xE2, 0x82, 0x41],
      [0xF0, 0x9F, 0x41],
      [0xF0, 0x9F, 0x98, 0x41],
      [0xE2, 0x82],
      [0xF0, 0x9F],
      [0xF0, 0x9F, 0x98],
      [0xE0, 0x9F, 0x80],
      [0xED, 0xA0, 0x80],
      [0xF0, 0x8F, 0x80, 0x80],
      [0xF4, 0x90, 0x80, 0x80],
      [0xE0, 0xA0, 0x80],
      [0xED, 0x9F, 0xBF],
      [0xF0, 0x90, 0x80, 0x80],
      [0xF4, 0x8F, 0xBF, 0xBF],
    ].map(bytes => decoder.decode(new Uint8Array(bytes)))
  `)
  expect(value).toEqual([
    '�A',
    '�A',
    '�A',
    '�',
    '�',
    '�',
    '���',
    '���',
    '����',
    '����',
    '\u0800',
    '\uD7FF',
    '\u{10000}',
    '\u{10FFFF}',
  ])
})

describe('sandbox → host', () => {
  test('a Response arrives as a real Response', async () => {
    const value = await run(`
      export default new Response('hello', {
        status: 201,
        statusText: 'Created',
        headers: { 'content-type': 'text/plain' },
      })
    `)
    expect(value).toBeInstanceOf(Response)
    const res = value as Response
    expect(res.status).toBe(201)
    expect(res.statusText).toBe('Created')
    expect(res.headers.get('content-type')).toBe('text/plain')
    await expect(res.text()).resolves.toBe('hello')
  })

  test('duplicate set-cookie survives — a Record could not carry this', async () => {
    const value = await run(`
      const r = new Response(null)
      r.headers.append('set-cookie', 'a=1')
      r.headers.append('set-cookie', 'b=2')
      export default r
    `)
    expect((value as Response).headers.getSetCookie()).toEqual(['a=1', 'b=2'])
  })

  test('a binary body survives byte for byte', async () => {
    const value = await run(
      `export default new Response(new Uint8Array([0, 1, 127, 128, 254, 255]))`,
    )
    const bytes = new Uint8Array(await (value as Response).arrayBuffer())
    expect([...bytes]).toEqual([0, 1, 127, 128, 254, 255])
  })

  test('a Request arrives as a real Request', async () => {
    const value = await run(`
      export default new Request('https://example.com/api?q=1', {
        method: 'POST',
        body: 'payload',
        headers: { 'x-custom': 'v' },
      })
    `)
    expect(value).toBeInstanceOf(Request)
    const req = value as Request
    expect(req.method).toBe('POST')
    expect(req.url).toBe('https://example.com/api?q=1')
    expect(req.headers.get('x-custom')).toBe('v')
    await expect(req.text()).resolves.toBe('payload')
  })

  test('Headers cross standalone', async () => {
    const value = await run(`export default new Headers([['x-a', '1'], ['content-type', 'b']])`)
    expect(value).toBeInstanceOf(Headers)
    expect((value as Headers).get('content-type')).toBe('b')
  })

  test('host types nest at any depth — Rust routes on internal fields', async () => {
    const value = await run(`
      export default { meta: 'm', list: [new Response('x', { status: 202 })] }
    `) as { meta: string, list: Response[] }
    expect(value.meta).toBe('m')
    expect(value.list[0]).toBeInstanceOf(Response)
    expect(value.list[0]!.status).toBe(202)
  })

  test('header names round-trip verbatim, whatever their shape', async () => {
    // Header names are not special-cased, so this checks that arbitrary names
    // survive the flat-array representation both codecs use.
    const names = [
      'content-type',
      'x-custom-thing',
      'a',
      'x'.repeat(200),
      'x-tRaCe-Id',
      'if-modified-since',
      'x-1234',
    ]
    const value = await run(`
      const r = new Response(null)
      for (const [n, v] of ${JSON.stringify(names.map((n) => [n, `v-${n}`]))}) r.headers.append(n, v)
      export default r
    `)
    const headers = (value as Response).headers
    for (const name of names)
      expect(headers.get(name), `header ${name}`).toBe(`v-${name}`)
  })

  test('ordinary values are unaffected by the host-object path', async () => {
    const value = await run(`
      export default { d: new Date(1700000000000), m: new Map([['k', 1]]), b: 10n,
                       t: new Uint8Array([1, 2]), s: new Set([3]) }
    `) as Record<string, unknown>
    expect(value.d).toBeInstanceOf(Date)
    expect((value.m as Map<string, number>).get('k')).toBe(1)
    expect(value.b).toBe(10n)
    expect([...(value.t as Uint8Array)]).toEqual([1, 2])
    expect([...(value.s as Set<number>)]).toEqual([3])
  })
})

describe('host → sandbox', () => {
  test('a Request passed as a data global arrives as a real Request', async () => {
    const request = new Request('https://example.com/in?x=1', {
      method: 'POST',
      body: 'from-host',
      headers: { 'content-type': 'text/plain', 'x-trace': 'abc' },
    })
    const value = await run(
      `export default [
         globalThis.req instanceof Request,
         globalThis.req.method,
         globalThis.req.url,
         globalThis.req.headers.get('x-trace'),
       ].join('|')`,
      { req: { kind: 'data', value: request } },
    )
    expect(value).toBe('true|POST|https://example.com/in?x=1|abc')
  })

  test('the body of an inbound Request is readable in the sandbox', async () => {
    const request = new Request('https://example.com/in', {
      method: 'POST',
      body: JSON.stringify({ n: 7 }),
      headers: { 'content-type': 'application/json' },
    })
    const value = await run(
      `export default (await globalThis.req.json()).n`,
      { req: { kind: 'data', value: request } },
    )
    expect(value).toBe(7)
  })

  test('a Response returned by a bridge handler arrives as a real Response', async () => {
    const value = await run(
      `const r = await globalThis.callHost()
       export default [r instanceof Response, r.status, await r.text()].join('|')`,
      {
        callHost: () => new Response('from-host', { status: 203 }),
      },
    )
    expect(value).toBe('true|203|from-host')
  })
})

describe('host → sandbox nesting', () => {
  test('a Response nested inside a data global becomes a real Response', async () => {
    const value = await run(
      `const r = globalThis.payload.deep.list[0]
       export default [r instanceof Response, r.status, await r.text()].join('|')`,
      {
        payload: {
          kind: 'data',
          value: { deep: { list: [new Response('nested', { status: 207 })] } },
        },
      },
    )
    expect(value).toBe('true|207|nested')
  })

  test('a bridge handler may return a nested Response', async () => {
    const value = await run(
      `const { res, meta } = await globalThis.callHost()
       export default [meta, res instanceof Response, res.status].join('|')`,
      { callHost: () => ({ meta: 'm', res: new Response(null, { status: 204 }) }) },
    )
    expect(value).toBe('m|true|204')
  })

  test('nesting is not capped — a Response 1000 levels down rehydrates', async () => {
    let deep: unknown = new Response('leaf', { status: 208 })
    for (let i = 0; i < 1000; i++) deep = { c: deep }
    const value = await run(
      `let d = 0, v = globalThis.payload
       while (!(v instanceof Response)) { v = v.c; d++ }
       export default [d, v.status, await v.text()].join('|')`,
      { payload: { kind: 'data', value: deep } },
    )
    expect(value).toBe('1000|208|leaf')
  })

  test('a bridge handler may return plain data hundreds of levels deep', async () => {
    let deep: unknown = { leaf: true }
    for (let i = 0; i < 500; i++) deep = [deep]
    const value = await run(
      `let d = 0, v = await globalThis.callHost()
       while (Array.isArray(v)) { v = v[0]; d++ }
       export default [d, v.leaf].join('|')`,
      { callHost: () => deep },
    )
    expect(value).toBe('500|true')
  })

  test('a cyclic graph sharing one Response keeps identity in the sandbox', async () => {
    const res = new Response(null, { status: 209 })
    const graph: Record<string, unknown> = { res, list: [res] }
    graph.self = graph
    ;(graph.list as unknown[]).push(graph)
    const value = await run(
      `const g = globalThis.payload
       export default [g.self === g, g.list[1] === g, g.res instanceof Response,
                       g.list[0] === g.res, g.res.status].join('|')`,
      { payload: { kind: 'data', value: graph } },
    )
    expect(value).toBe('true|true|true|true|209')
  })

  test('host types inside Map and Set rehydrate, keys included', async () => {
    const h = new Headers([['x-a', '1']])
    const r = new Response(null, { status: 210 })
    const value = await run(
      `const [[k0], [k1, v1], [k2]] = [...globalThis.payload.m]
       const [s0, s1] = [...globalThis.payload.s]
       export default [k0, k1 instanceof Headers, k1.get('x-a'), v1 instanceof Response, v1.status, k2,
                       s0, s1 === v1].join('|')`,
      {
        payload: {
          kind: 'data',
          value: { m: new Map<unknown, unknown>([['first', 1], [h, r], ['last', 2]]), s: new Set<unknown>([0, r]) },
        },
      },
    )
    expect(value).toBe('first|true|1|true|210|last|0|true')
  })

  test('a bridge handler may return host types inside Map and Set', async () => {
    const value = await run(
      `const { m, s } = await globalThis.callHost()
       export default [m.get('r') instanceof Response, [...s][0] instanceof Headers, [...s][0].get('x-a')].join('|')`,
      { callHost: () => ({ m: new Map([['r', new Response(null)]]), s: new Set([new Headers([['x-a', '1']])]) }) },
    )
    expect(value).toBe('true|true|1')
  })

  test('a cyclic graph may come back from a bridge handler', async () => {
    const graph: Record<string, unknown> = { req: new Request('https://ex.com/') }
    graph.self = graph
    const value = await run(
      `const g = await globalThis.callHost()
       export default [g.self === g, g.req instanceof Request, g.req.url].join('|')`,
      { callHost: () => graph },
    )
    expect(value).toBe('true|true|https://ex.com/')
  })

  test('call() arguments may be deep and cyclic', async () => {
    const prefix = await sandbox.prepare({
      id: crypto.randomUUID(),
      code: `export function probe(deep, cyc) {
               let d = 0, v = deep
               while (!(v instanceof Response)) { v = v.c; d++ }
               return [d, v.status, cyc.self === cyc, cyc.res instanceof Response].join('|')
             }`,
    })
    try {
      let deep: unknown = new Response(null, { status: 211 })
      for (let i = 0; i < 1000; i++) deep = { c: deep }
      const cyc: Record<string, unknown> = { res: new Response(null) }
      cyc.self = cyc
      const result = await prefix.call({ export: 'probe', args: [deep, cyc] })
      if (!result.ok)
        throw new Error(`${result.error.code}: ${result.error.message}`)
      expect(result.value).toBe('1000|211|true|true')
    } finally {
      await prefix.dispose()
    }
  })

  test('a Proxy without host types still crosses as a plain copy', async () => {
    const proxied = new Proxy({ a: 1 }, { get: (t, k) => (k === 'b' ? 2 : Reflect.get(t, k)), ownKeys: () => ['a', 'b'], getOwnPropertyDescriptor: () => ({ enumerable: true, configurable: true }) })
    const value = await run(
      `const v = await globalThis.callHost(); export default [v.a, v.b].join('|')`,
      { callHost: () => ({ p: proxied }).p },
    )
    expect(value).toBe('1|2')
  })
})

describe('refusals', () => {
  test('a non-serializable body reports ERR_TYPE_NOT_SERIALIZABLE', async () => {
    // `_b` is reachable from sandbox code, so this is the codec's own gate
    // rather than the constructor's.
    const result = await sandbox.run({
      code: `const r = new Response('x')
             Object.defineProperty(r, '_b', { value: new DataView(new ArrayBuffer(2)) })
             export default r`,
    })
    expect(result.ok).toBe(false)
    if (!result.ok) {
      expect(result.error.code).toBe('ERR_TYPE_NOT_SERIALIZABLE')
      expect(result.error.message).toMatch(/null, a string, or a Uint8Array/)
    }
  })

  test('too many headers reports ERR_TYPE_NOT_SERIALIZABLE', async () => {
    const result = await sandbox.run({
      code: `const r = new Response(null)
             for (let i = 0; i < 1025; i++) r.headers.append('x-h' + i, 'v')
             export default r`,
    })
    expect(result.ok).toBe(false)
    if (!result.ok)
      expect(result.error.code).toBe('ERR_TYPE_NOT_SERIALIZABLE')
  })

  test('a reserved global name is rejected', async () => {
    await expect(sandbox.run({
      code: `export default 1`,
      globals: { Response: { kind: 'data', value: 1 } } as never,
    })).rejects.toMatchObject({ code: 'ERR_RESERVED_NAME' })
  })
})

describe('platform parity — the sandbox throws where Node throws', () => {
  test.each([
    ['status below the range', `new Response(null, { status: 101 })`],
    ['status above the range', `new Response(null, { status: 600 })`],
    ['non-ByteString statusText', `new Response(null, { statusText: '世' })`],
    ['statusText with a newline', `new Response(null, { statusText: 'a\\nb' })`],
    ['non-ByteString header value', `new Response(null, { headers: { 'x-a': '世' } })`],
    ['forbidden method', `new Request('https://ex.com/', { method: 'CONNECT' })`],
    ['URL with credentials', `new Request('http://user:pass@ex.com/')`],
    ['statusText with a control char', `new Response(null, { statusText: 'a\\u0001b' })`],
  ])('%s is a user-code error, not a host throw', async (_label, expr) => {
    const result = await sandbox.run({ code: `export default ${expr}` })
    expect(result.ok).toBe(false)
    if (!result.ok)
      expect(result.error.code).toBe('ERR_USER_CODE')
  })

  test('Response.error() survives the crossing', async () => {
    const value = await run(`export default Response.error()`)
    expect(value).toBeInstanceOf(Response)
    expect((value as Response).status).toBe(0)
    expect((value as Response).type).toBe('error')
  })

  test('a consumed body does not come back to life', async () => {
    const value = await run(
      `const r = new Response('secret')
       await r.text()
       export default r`,
    )
    expect((value as Response).bodyUsed).toBe(false)
    await expect((value as Response).text()).resolves.toBe('')
  })

  // The sandbox validates header content at construction, but the backing
  // `_l` slot is writable, so guest code can plant a CR/LF value that skips
  // that check. iso4 does not re-validate header *content* at the boundary;
  // the host reconstruction (`new globalThis.Headers` via undici) does, so a
  // smuggled value is rejected on the way in rather than reaching the network.
  // The rejection surfaces as a decode error from `run()`, and the sandbox
  // stays usable afterwards. This pins that containment and backs the note in
  // `@iso4/fetch`'s README.
  test('a header value smuggled past sandbox validation is rejected on the host, not forwarded', async () => {
    await expect(
      sandbox.run({
        code: `
          const r = new Response('x')
          r.headers._l = ['x-injected', 'a\\r\\nevil: 1']
          export default r
        `,
      }),
    ).rejects.toThrow(/invalid header value/i)

    // The failure did not desync the connection — the next run works.
    const after = await run(`export default new Response('ok').status`)
    expect(after).toBe(200)
  })

  // clone() must produce independent bodies: a buffer body is copied, not
  // aliased, so mutating one side's bytes cannot reach through to the other.
  test('Response.clone gives the clone an independent body buffer', async () => {
    const value = await run(`
      const r = new Response(new Uint8Array([1, 2, 3]))
      const c = r.clone()
      const rb = await r.bytes()
      rb[0] = 0xff
      const cb = await c.bytes()
      export default cb[0]
    `)
    expect(value).toBe(1)
  })

  test('Request.clone gives the clone an independent body buffer', async () => {
    const value = await run(`
      const r = new Request('https://example.com/', { method: 'POST', body: new Uint8Array([1, 2, 3]) })
      const c = r.clone()
      const rb = await r.bytes()
      rb[0] = 0xff
      const cb = await c.bytes()
      export default cb[0]
    `)
    expect(value).toBe(1)
  })
})
