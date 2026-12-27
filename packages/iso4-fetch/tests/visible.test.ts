import { readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import type { AddressInfo } from 'node:net'
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest'
import { createSafeFetch } from '../src/index.js'
import type { SafeFetchOptions } from '../src/index.js'

// The rows of `visible-values.txt`: kind, name, value and what 0 means.
const ROWS = readFileSync(new URL('../src/visible-values.txt', import.meta.url), 'utf8')
  .split('\n')
  .filter((line) => line && !line.startsWith('#'))
  .map((line) => line.split(' | '))

// The names of the headers the last request came with.
let seen: string[] = []
const server = createServer((req, res) => {
  seen = Object.keys(req.headers).sort()
  if (req.url === '/silent')
    return
  if (req.url === '/redirect')
    res.writeHead(302, { location: '/' })
  res.end(req.url === '/empty' ? '' : 'text')
})
let origin: string

beforeAll(async () => {
  await new Promise<void>((resolve) => {
    server.listen(0, '127.0.0.1', resolve)
  })
  origin = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
})

afterAll(() => {
  server.closeAllConnections()
  server.close()
})

function get(path: string, options: SafeFetchOptions = {}): Promise<{ status: number }> {
  return createSafeFetch({ policy: () => true, pinDns: false, ...options }).handler(`${origin}${path}`)
}

// Whether a rule for 127.0.0.1 lets the URL through. Nothing listens there, so "denied" is what tells.
async function allowed(url: string, rule: { port?: number, httpsOnly?: boolean }): Promise<boolean> {
  const { handler } = createSafeFetch({ rules: { host: '127.0.0.1', routes: [{ path: '/**' }], ...rule }, pinDns: false, timeoutMs: 1 })
  return handler(url).then(() => true, (error: Error) => !error.message.includes('denied'))
}

// The request arrives with the headers of a plain `fetch`.
async function noMiddleware(): Promise<void> {
  const rules = { host: '127.0.0.1', port: Number(new URL(origin).port), httpsOnly: false, routes: [{ path: '/**' }] }
  expect((await createSafeFetch({ rules, pinDns: false }).handler(origin)).status).toBe(200)
  const names = seen
  await fetch(origin)
  expect(names).toEqual(seen)
}

// One check per row whose value is text, by name and value.
const VALUES: Record<string, () => Promise<void>> = {
  'FetchOriginRule.httpsOnly | true': async () => {
    expect(await allowed('http://127.0.0.1/', {})).toBe(false)
    expect(await allowed('http://127.0.0.1/', { httpsOnly: false })).toBe(true)
  },
  'FetchOriginRule.middleware | none': noMiddleware,
  'FetchRouteRule.middleware | none': noMiddleware,
  'SafeFetchOptions.middleware | none': noMiddleware,
  'SafeFetchOptions.onDenied | none': async () => {
    const logs = (['log', 'warn', 'error'] as const).map((name) => vi.spyOn(console, name))
    await expect(get('/', { policy: () => false })).rejects.toThrow('denied')
    logs.forEach((log) => expect(log).not.toHaveBeenCalled())
    vi.restoreAllMocks()
  },
  'SafeFetchOptions.policy | none, required without rules': async () => {
    expect(() => createSafeFetch({})).toThrow(TypeError)
  },
  'SafeFetchOptions.rules | none, required without policy': async () => {
    expect(() => createSafeFetch({})).toThrow(TypeError)
  },
  'FetchOriginRule.port | 443 for https, 80 for http': async () => {
    expect(await allowed('https://127.0.0.1:443/', {})).toBe(true)
    expect(await allowed('http://127.0.0.1:80/', { httpsOnly: false })).toBe(true)
    expect(await allowed('https://127.0.0.1:444/', {})).toBe(false)
    expect(await allowed('http://127.0.0.1:81/', { httpsOnly: false })).toBe(false)
  },
  'FetchRouteRule.methods | every method': async () => {
    const { handler } = createSafeFetch({ rules: { host: '127.0.0.1', port: Number(new URL(origin).port), httpsOnly: false, routes: [{ path: '/**' }] }, pinDns: false })
    for (const method of ['GET', 'POST', 'DELETE', 'PROPFIND'])
      expect((await handler(origin, { method })).status).toBe(200)
  },
  'SafeFetchOptions.pinDns | true': async () => {
    await expect(createSafeFetch({ policy: () => true }).handler(origin)).rejects.toThrow('private/reserved')
  },
}

// One check per row that says what 0 means, by name and meaning.
const ZEROS: Record<string, () => Promise<void>> = {
  'SafeFetchOptions.maxBodyBytes | only empty bodies from the network': async () => {
    expect((await get('/empty', { maxBodyBytes: 0 })).status).toBe(200)
    await expect(get('/', { maxBodyBytes: 0 })).rejects.toThrow('maxBodyBytes')
  },
  'SafeFetchOptions.maxRedirects | a redirect is returned, not followed': async () => {
    expect((await get('/redirect', { maxRedirects: 0 })).status).toBe(302)
  },
  'SafeFetchOptions.timeoutMs | the request times out at once': async () => {
    const timeout = vi.spyOn(AbortSignal, 'timeout')
    // A server that never answers, so only the timeout can end the request.
    await expect(get('/silent', { timeoutMs: 0 })).rejects.toThrow('timeout')
    expect(timeout.mock.calls).toEqual([[0]])
    vi.restoreAllMocks()
  },
}

describe('visible-values.txt', () => {
  it('has a check for every row with a text or a meaning of 0', () => {
    expect(ROWS.filter(([, , value]) => !value!.startsWith('=')).map(([, name, value]) => `${name} | ${value}`).sort())
      .toEqual(Object.keys(VALUES).sort())
    expect(ROWS.flatMap(([, name, , zero]) => zero ? [`${name} | ${zero.replace('0: ', '')}`] : []).sort())
      .toEqual(Object.keys(ZEROS).sort())
  })

  it.each(Object.entries(VALUES))('%s', (_, check) => check())
  it.each(Object.entries(ZEROS))('0: %s', (_, check) => check())
})
