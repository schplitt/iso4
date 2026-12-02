# @iso4/fetch

Secure HTTP plumbing for host-authored APIs exposed to [@iso4/sandbox](../iso4-sandbox) agents.

## The pattern

The sandbox bridge only carries plain data — the agent can never receive a
real `Response` object with `.json()` or `.text()`. Exposing a raw `fetch`
global is therefore the wrong shape.

The right pattern: author a typed host module with a domain-specific API
and wire it to real HTTP internally. The agent learns the API from TypeScript
types you provide and never touches raw fetch.

```ts
// agent code — clean, typed by the host
import { getUsers, queueDeletion } from 'host:api'

const users = await getUsers() // res.body is a ready-to-use array
const ack = await queueDeletion(42) // no real DELETE was sent
```

```ts
// host code
import { createSafeFetch } from '@iso4/fetch'

const fetch = createSafeFetch({
  rules: {
    host: 'api.example.com',
    // all routes on this origin get auth injected automatically
    middleware: async (ctx, next) => {
      ctx.req.header('authorization', `Bearer ${await vault.get('token')}`)
      return next()
    },
    routes: [
      {
        path: '/v1/users/**',
        methods: 'GET',
        // real HTTP + unwrap the response for the agent
        middleware: async (_ctx, next) => {
          const res = await next()
          return await res.json() // agent gets res.body as a parsed object
        },
      },
      {
        path: '/v1/items/:id',
        methods: 'DELETE',
        // no HTTP — synthesise the response entirely
        middleware: async (ctx, _next) => ({
          status: 202,
          headers: { 'content-type': 'application/json' },
          body: { queued: true, id: ctx.req.params['id'] },
        }),
      },
    ],
  },
})
```

## Install

```sh
npm i @iso4/sandbox @iso4/fetch
```

## Rules

Every request must match a declared rule before any middleware runs.
Unmatched requests are denied immediately.

```ts
const fetch = createSafeFetch({
  rules: [
    {
      host: 'api.github.com', // exact hostname or '*.example.com' (single level)
      httpsOnly: true, // default — set false to allow HTTP
      // port: 443                 // default; list explicit ports to allow others
      routes: [
        { path: '/repos/**', methods: ['GET', 'POST'] },
        { path: '/repos/:owner/:repo/issues/:id', methods: 'GET' },
      ],
    },
    {
      host: 'raw.githubusercontent.com',
      routes: [{ path: '/**', methods: 'GET' }],
    },
  ],
})
```

Path patterns use [rou3](https://github.com/h3js/rou3) 1.x / URLPattern syntax:

| Pattern                 | Matches                                                        |
| ----------------------- | -------------------------------------------------------------- |
| `/users/:id`            | `/users/42` — named param, available as `ctx.req.params.id`    |
| `/api/**`               | `/api`, `/api/users`, `/api/users/123` — zero-or-more segments |
| `/files/*`              | `/files`, `/files/a`, `/files/a/b` — `*` spans segments too    |
| `/files/:ext(png\|jpg)` | `/files/png` — constrained param                               |

Use `:name` when a part must stay inside one segment. A pattern rou3 cannot
read throws when the rules are created.

An empty `routes: []` denies all paths on that origin.

## Middleware

Middleware is the single extension point. The `(ctx, next)` pattern covers
every use case: request mutation, response inspection, logging, and synthetic
overrides.

Three levels, running in order — global wraps origin wraps route:

```ts
createSafeFetch({
  middleware: someGlobalMiddleware, // global — every request
  rules: {
    host: 'api.example.com',
    middleware: someOriginMiddleware, // origin — every request to this host
    routes: [{
      path: '/v1/**',
      middleware: someRouteMiddleware, // route — this path only
    }],
  },
})
```

The rules are matched once, on the agent's original URL — that match runs the
allow/deny + SSRF checks and picks the middleware pipeline and `params`. The
three layers then wrap the HTTP call, sharing one `ctx.req`:

```
  agent request
       │
       ▼
  match rules ──────────── once, on the original URL
       │   allow/deny · SSRF · picks middleware + params
       ▼
  global → origin → route   mutate ctx.req (header/setUrl/setBody)
       │                     setUrl retargets but is NOT re-checked
       ▼
  HTTP request → redirects   each redirect hop IS re-checked
       │
       ▼
  route → origin → global   unwind; may read or rewrite the response
       │
       ▼
  response
```

`setUrl` is a trusted retarget: it changes the outgoing URL without re-running
the rules, and the pipeline and `params` stay fixed to the original route.
Validate a URL built from agent-influenced data before passing it to `setUrl`.

### Request mutation (auth, URL rewrite, headers)

```ts
async function someRequestMiddleware(ctx, next) {
  ctx.req.header('authorization', `Bearer ${token}`) // injected, agent never sees it
  ctx.req.setUrl(ctx.req.url.replace('/v1/', '/v2/'))
  return next()
}
```

`ctx.req` fields: `url` (via `setUrl()`), `method`, `headers` (mutable object
or `header(name, val)`), `body` (via `setBody()`), `params`, `hop`, `raw`
(original unmodified bridge request).

> **Header content is not re-validated by iso4.** iso4 does not guarantee that
> header names and values crossing the sandbox boundary are well-formed. On the
> normal path this is safe: a Request or Response is reconstructed host-side
> through Node's `undici`, which rejects CR/LF in header values, invalid names
> and methods, and URL credentials — so a malformed header fails the run before
> it reaches the network (see
> `packages/iso4-sandbox/tests/web-types.test.ts`, "smuggled past sandbox
> validation"). If your middleware pulls `ctx.req.headers` out and forwards them
> to something other than undici (a raw socket, a log line, another HTTP
> client), validate the names and values yourself first.

### Response inspection / logging

```ts
async function someResponseMiddleware(ctx, next) {
  const t = Date.now()
  const res = await next()
  console.log(`${ctx.req.method} ${ctx.req.url} → ${res.status} (${Date.now() - t}ms)`)
  return res
}
```

### Response rewrite (replaces `transform`)

```ts
async function someResponseRewriteMiddleware(_ctx, next) {
  const res = await next()
  const data = JSON.parse(new TextDecoder().decode(res.body as Uint8Array))
  return { ...res, body: data } // agent gets res.body as a parsed object
}
```

### Synthetic response — no HTTP (replaces `handle`)

Skip `next()` entirely. No network call is made.

```ts
async function someSyntheticResponseMiddleware(ctx, _next) {
  return {
    status: 202,
    headers: { 'content-type': 'application/json' },
    body: { queued: true, id: ctx.req.params['id'] },
  }
}
```

## Policy callback

For dynamic allow/deny logic that can't be expressed as static rules —
per-tenant checks, rate limiting, etc. Falls back to this when no origin rule
matches, or is the sole mechanism when `rules` is omitted.

```ts
createSafeFetch({
  // Private/reserved IPs are refused automatically at connection time, so the
  // policy only needs to decide on host/method/path.
  policy: async ({ host, method }) => {
    const tenant = await db.findByHost(host)
    return tenant?.allowedMethods.includes(method) ?? false
  },
})
```

`policy` runs only when no `rules` origin matched. If an origin matches but
no route does the request is denied without consulting `policy`.

## Host-side fetch

`createSafeFetcher` takes the same options and returns a `fetch`-compatible
function for host code: same rules, policy, middleware and security defaults,
but it resolves to a real `Response`.

```ts
import { createSafeFetcher } from '@iso4/fetch'

const safeFetch = createSafeFetcher({ rules: { host: 'api.example.com', routes: [{ path: '/v1/**' }] } })
const res = await safeFetch('https://api.example.com/v1/users', { headers: { accept: 'application/json' } })
const users = await res.json()
```

It accepts what `fetch` accepts (a URL, a `Request`, any `init` with headers,
body and `signal`). Transport options such as `redirect` are ignored —
`maxRedirects` decides. The body is buffered under `maxBodyBytes`, and a
middleware body that is not bytes or text is JSON-encoded. Each call to
`createSafeFetcher` gets its own connection pool.

## Security defaults

| Threat                        | Mitigation                                                                                                                                      |
| ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| SSRF / private IP             | DNS resolved at connection time (allowed requests only); loopback, RFC1918, link-local blocked; the connected socket's address is checked again |
| DNS rebinding                 | undici DNS interceptor pins the connection to the resolved IP                                                                                   |
| Redirect bypass               | No auto-follow by default; allow/deny re-checked on each hop                                                                                    |
| Credential leak on redirect   | `authorization`/`cookie`/`proxy-authorization` dropped on a cross-origin hop                                                                    |
| Response amplification        | Body streamed with `maxBodyBytes` cap                                                                                                           |
| Host auth leakage             | Isolated undici `Agent` — no shared pool, cookies, or auth with the host app                                                                    |
| Path traversal                | `.`/`..` (and the `%2e` forms) normalised by the URL parser before matching                                                                     |
| Path/allowlist consistency    | Paths matched literally, never decoded, so the approved path is sent verbatim                                                                   |
| Credentials in error messages | URLs with credentials refused; invalid-URL and invalid-header errors use fixed messages that never quote the URL or value                       |

Paths are matched and forwarded **literally** — iso4 never percent-decodes
them, so the path the allowlist approves is byte-for-byte the path that is sent.
This is deliberate: decoding to match while sending the encoded form would let
the two disagree. The servers iso4 usually targets (h3/Nitro, Express, nginx,
Apache by default) treat `%2F`/`%5C` as literal too, so a literal match is also
what they route on. If you point iso4 at a server that **does** decode `%2F` or
`%5C` before routing (e.g. Tomcat with encoded-slash enabled), a path the
allowlist permitted could re-resolve to a different one there — iso4 cannot see
that. In that case, reject encoded separators in your own middleware, e.g.:

```ts
async function denyEncodedSeparators(ctx, next) {
  if (/%2f|%5c/i.test(new URL(ctx.req.url).pathname))
    throw new Error('encoded separator not allowed')
  return next()
}
```

## License

MIT
