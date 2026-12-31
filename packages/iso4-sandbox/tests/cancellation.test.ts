import { getEventListeners } from 'node:events'
import { afterAll, beforeAll, describe, expect, test, vi } from 'vitest'
import type { Sandbox } from '../src/index.js'
import { createSandbox } from '../src/index.js'

let sandbox: Sandbox

beforeAll(async () => {
  sandbox = await createSandbox({ maxConcurrentRuns: 1 })
})

afterAll(async () => {
  await sandbox?.dispose()
})

const code = `
  export async function held() { await hold(); return 1 }
  export function ready() { return 1 }
  export function background() { waitUntil(new Promise(() => {})); return 1 }
  export function heldBackground() { waitUntil(hold()); return 1 }
  export function stream() {
    return new Response((async function* () {
      yield 'first'
      await hold()
      yield 'last'
    })())
  }
`

interface Signals {
  signal?: AbortSignal
  hardAbortSignal?: AbortSignal
}

async function fixture(api: string) {
  const entered = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  const globals = {
    hold: () => {
      entered.resolve()
      return release.promise
    },
  }
  const prefix = await sandbox.prepare({ id: crypto.randomUUID(), code, globals })
  const options = (name: string, signals: Signals = {}) => ({
    code,
    globals,
    call: { export: name },
    export: name,
    limits: { graceMs: 120_000 },
    ...signals,
  })
  const start = (input: ReturnType<typeof options>) => api === 'run' ? sandbox.run(input) : prefix.call(input)
  return {
    entered: entered.promise,
    release: release.resolve,
    options,
    start,
    async [Symbol.asyncDispose]() {
      release.resolve()
      await prefix.dispose({ mode: 'abort' })
    },
  }
}

async function queued(count: number): Promise<void> {
  await vi.waitFor(async () => expect((await sandbox.stats()).queueDepth).toBe(count))
}

describe.each(['run', 'prefix.call'])('%s cancellation', (api) => {
  describe.each(['signal', 'hardAbortSignal'] as const)('%s', (key) => {
    test.each(['object', 'undefined', 'unreadable'])('queued and sent calls preserve the %s reason through a listener wrapper', async (kind) => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const { signal } = controller
      signal.addEventListener('abort', (event) => event.stopImmediatePropagation())
      // A compatibility layer forwards only the public listener options.
      const add = signal.addEventListener.bind(signal)
      const register = vi.spyOn(signal, 'addEventListener').mockImplementation((type, listener, options) => {
        add(type, listener, typeof options === 'object' ? { once: options.once, capture: options.capture } : options)
      })
      const reason = kind === 'undefined' ? undefined : { stop: true }
      const read = vi.fn(() => {
        signal.dispatchEvent(new Event('abort'))
        if (kind === 'unreadable')
          throw new Error('reason unavailable')
        return reason
      })
      Object.defineProperty(signal, 'reason', { get: read })
      const input = f.options('held', { [key]: signal })
      const running = f.start(input)
      await f.entered
      const waiting = f.start(input)
      await queued(1)
      signal.dispatchEvent(new Event('abort'))
      signal.dispatchEvent(new Event('abort'))
      expect(read).not.toHaveBeenCalled()
      expect(getEventListeners(signal, 'abort')).toHaveLength(3)
      controller.abort('stop')
      expect(getEventListeners(signal, 'abort')).toHaveLength(1)
      const results = await Promise.all([waiting, running])
      for (const result of results) {
        expect(result).toMatchObject({ status: 'aborted', error: { code: 'ERR_ABORTED' } })
        if (result.status === 'aborted') {
          if (kind === 'unreadable') {
            expect(result.reason).toBeInstanceOf(DOMException)
            expect(result.reason).toHaveProperty('name', 'AbortError')
          } else {
            expect(result.reason).toBe(reason)
          }
        }
      }
      expect(register).not.toHaveBeenCalled()
      expect(read).toHaveBeenCalledTimes(2)
      expect(await f.start(f.options('ready'))).toMatchObject({ ok: true, value: 1 })
    })

    test.each(['object', 'undefined', 'unreadable'])('lazy cancellation reads the %s reason only once', async (kind) => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const { signal } = controller
      const reason = kind === 'undefined' ? undefined : { stop: true }
      const read = vi.fn<() => unknown>().mockReturnValue('second read').mockImplementationOnce(() => {
        if (kind === 'unreadable')
          throw new Error('reason unavailable')
        return reason
      })
      // A lazy deadline expires on the next public state check or on guest entry.
      const expired = vi.fn(() => {
        controller.abort()
        return true
      }).mockReturnValueOnce(false)
      Object.defineProperties(signal, { aborted: { get: expired }, reason: { get: read } })
      const pending = f.start(f.options('held', { [key]: signal }))
      await Promise.race([f.entered, pending])
      controller.abort()
      const result = await pending
      expect(result).toMatchObject({ status: 'aborted', error: { code: 'ERR_ABORTED' } })
      if (result.status === 'aborted') {
        if (kind === 'unreadable')
          expect(result.reason).toHaveProperty('name', 'AbortError')
        else
          expect(result.reason).toBe(reason)
      }
      expect(read).toHaveBeenCalledOnce()
    })

    test.each(['before', 'after'])('observes cancellation %s listener registration during setup', async (when) => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const { signal } = controller
      const read = vi.fn(() => 'stop')
      Object.defineProperty(signal, 'reason', { get: read })
      const add = EventTarget.prototype.addEventListener
      const spy = vi.spyOn(EventTarget.prototype, 'addEventListener').mockImplementation(function (this: EventTarget, type, listener, options) {
        if (this === signal && when === 'before')
          controller.abort()
        add.call(this, type, listener, options)
        if (this === signal && when === 'after')
          controller.abort()
      })
      try {
        expect(await f.start(f.options('ready', { [key]: signal }))).toMatchObject({ status: 'aborted', reason: 'stop' })
      } finally {
        spy.mockRestore()
      }
      expect(read).toHaveBeenCalledOnce()
      expect(getEventListeners(signal, 'abort')).toHaveLength(0)
    })

    test('two queued calls sharing options keep separate signals', async () => {
      await using f = await fixture(api)
      await using blocker = await fixture(api)
      const holder = blocker.start(blocker.options('held'))
      await blocker.entered
      const first = new AbortController()
      const second = new AbortController()
      const input = f.options('held', { [key]: first.signal })
      const a = f.start(input)
      await queued(1)
      input[key] = second.signal
      const b = f.start(input)
      await queued(2)
      blocker.release()
      expect(await holder).toMatchObject({ ok: true })
      await f.entered
      second.abort('second')
      expect(await b).toMatchObject({ status: 'aborted', reason: 'second' })
      first.abort('first')
      f.release()
      expect(await a).toMatchObject({ status: 'aborted', reason: 'first' })
    })

    test.each([true, false])('keeps the queued signal choice when initially present is %s', async (present) => {
      await using f = await fixture(api)
      await using blocker = await fixture(api)
      const holder = blocker.start(blocker.options('held'))
      await blocker.entered
      const controller = new AbortController()
      const input = f.options('held', present ? { [key]: controller.signal } : {})
      const pending = f.start(input)
      await queued(1)
      if (present)
        delete input[key]
      else
        input[key] = controller.signal
      blocker.release()
      await holder
      await f.entered
      controller.abort('stop')
      f.release()
      expect(await pending).toMatchObject(present
        ? { status: 'aborted', reason: 'stop' }
        : { ok: true, value: 1 })
    })

    test.each(['object', 'undefined', 'unreadable'])('first capture reads the %s reason once after abort during serialization', async (kind) => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const reason = kind === 'undefined' ? undefined : { stop: true }
      const read = vi.fn<() => unknown>().mockReturnValue({ stop: false }).mockImplementationOnce(() => {
        if (kind === 'unreadable')
          throw new Error('reason unavailable')
        return reason
      })
      Object.defineProperty(controller.signal, 'reason', { get: read })
      const input = f.options('ready', { [key]: controller.signal })
      const args = [{
        get value() {
          controller.abort()
          return 1
        },
      }]
      const withArgs = { ...input, args, call: { ...input.call, args } }
      using register = vi.spyOn(EventTarget.prototype, 'addEventListener')
      const result = await f.start(withArgs)
      expect(register.mock.contexts.filter(target => target === controller.signal)).toHaveLength(0)
      expect(result).toMatchObject({ status: 'aborted', error: { code: 'ERR_ABORTED' } })
      if (result.status === 'aborted') {
        if (kind === 'unreadable') {
          expect(result.reason).toBeInstanceOf(DOMException)
          expect(result.reason).toHaveProperty('name', 'AbortError')
        } else {
          expect(result.reason).toBe(reason)
        }
      }
      expect(read).toHaveBeenCalledOnce()
    })

    test('initial reason errors reject locally, cancellation during serialization still aborts', async () => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const error = new Error('reason unavailable')
      Object.defineProperty(controller.signal, 'reason', { get() {
        throw error
      } })
      const input = f.options('ready', { [key]: controller.signal })
      const pending = f.start(input)
      controller.abort()
      expect(await pending).toMatchObject({ status: 'aborted', reason: { name: 'AbortError' } })
      await expect(f.start(input)).rejects.toBe(error)
      expect(await f.start(f.options('ready'))).toMatchObject({ ok: true })
    })

    test('captures after argument processing and keeps cancellation until background work ends', async () => {
      await using f = await fixture(api)
      const before = new AbortController()
      const after = new AbortController()
      const input = f.options('background', { [key]: before.signal })
      const pending = f.start(input)
      input[key] = after.signal
      before.abort()
      const result = await pending
      expect(result).toMatchObject({ ok: true, value: 1 })
      input[key] = new AbortController().signal
      Object.defineProperty(after.signal, 'reason', { get() {
        throw new Error('reason unavailable')
      } })
      after.abort()
      if (result.ok)
        expect(await result.waitUntil).toMatchObject({ status: 'truncated' })
      expect(await pending).toBe(result)
      expect(result).toMatchObject({ ok: true, value: 1 })
    })

    test.each(['heldBackground', 'stream'])('releases the live source after %s completes normally', async (name) => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const { signal } = controller
      const read = vi.fn(() => 'late')
      Object.defineProperty(signal, 'reason', { get: read })
      const pending = f.start(f.options(name, { [key]: signal }))
      const result = await pending
      expect(result.ok).toBe(true)
      if (!result.ok)
        return
      const body = name === 'stream' ? (result.value as Response).text() : undefined
      await f.entered
      expect(getEventListeners(signal, 'abort')).toHaveLength(1)
      f.release()
      if (body !== undefined)
        expect(await body).toBe('firstlast')
      else
        expect(await result.waitUntil).toMatchObject({ status: 'settled' })
      await vi.waitFor(() => expect(getEventListeners(signal, 'abort')).toHaveLength(0))
      expect(signal.aborted).toBe(false)
      controller.abort()
      expect(read).not.toHaveBeenCalled()
      expect(await pending).toBe(result)
      expect(result.ok).toBe(true)
    })

    test('stream-only work keeps the observer until the body finishes', async () => {
      await using f = await fixture(api)
      const controller = new AbortController()
      const read = vi.fn(() => 'stop')
      Object.defineProperty(controller.signal, 'reason', { get: read })
      const result = await f.start(f.options('stream', { [key]: controller.signal }))
      expect(result.ok).toBe(true)
      if (!result.ok)
        return
      expect(result.waitUntil).toBeUndefined()
      const body = (result.value as Response).text()
      await f.entered
      controller.abort()
      expect(read).toHaveBeenCalledOnce()
      await expect(body).rejects.toThrow()
      expect(result.ok).toBe(true)
    })
  })

  test('a partial setup failure releases the first observer and stays local', async () => {
    await using f = await fixture(api)
    const controller = new AbortController()
    const read = vi.fn()
    Object.defineProperty(controller.signal, 'reason', { get: read })
    const failure = new Error('registration unavailable')
    const second = new AbortController()
    const add = EventTarget.prototype.addEventListener
    const spy = vi.spyOn(EventTarget.prototype, 'addEventListener').mockImplementation(function (this: EventTarget, type, listener, options) {
      add.call(this, type, listener, options)
      if (this === second.signal)
        throw failure
    })
    try {
      await expect(f.start(f.options('ready', { signal: controller.signal, hardAbortSignal: second.signal }))).rejects.toBe(failure)
    } finally {
      spy.mockRestore()
    }
    expect(getEventListeners(second.signal, 'abort')).toHaveLength(0)
    expect(getEventListeners(controller.signal, 'abort')).toHaveLength(0)
    controller.abort()
    expect(read).not.toHaveBeenCalled()
    expect(await f.start(f.options('ready'))).toMatchObject({ ok: true })
  })

  test('one source for both signals supplies the cancellation reason once', async () => {
    await using f = await fixture(api)
    const controller = new AbortController()
    const { signal } = controller
    const reason = { stop: true }
    const read = vi.fn(() => reason)
    Object.defineProperty(signal, 'reason', { get: read })
    const pending = f.start(f.options('held', { signal, hardAbortSignal: signal }))
    await f.entered
    controller.abort(reason)
    const result = await pending
    expect(result).toMatchObject({ status: 'aborted', error: { code: 'ERR_ABORTED' } })
    if (result.status === 'aborted')
      expect(result.reason).toBe(reason)
    expect(read).toHaveBeenCalledOnce()
    expect(getEventListeners(signal, 'abort')).toHaveLength(0)
  })

  test('completed calls release both observers on a reused signal', async () => {
    await using f = await fixture(api)
    const controller = new AbortController()
    const read = vi.fn()
    Object.defineProperty(controller.signal, 'reason', { get: read })
    const input = f.options('ready', { signal: controller.signal, hardAbortSignal: controller.signal })
    for (let i = 0; i < 3; i++)
      expect(await f.start(input)).toMatchObject({ ok: true })
    controller.abort()
    expect(read).not.toHaveBeenCalled()
  })
})
