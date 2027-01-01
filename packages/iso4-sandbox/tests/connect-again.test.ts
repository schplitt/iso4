import { channel } from 'node:diagnostics_channel'
import type { Socket } from 'node:net'
import { expect, test } from 'vitest'
import { createSandbox } from '../src/index.js'

const clients = channel('net.client.socket')

test.each(['startup', 'run'])('busy Node during %s reconnects before sending guest code', async (phase) => {
  const sockets: Socket[] = []
  function observe(message: unknown): void {
    const { socket } = message as { socket: Socket }
    socket.once('connect', () => {
      // Only established sockets count. Startup can poll before the child listens.
      sockets.push(socket)
      if (sockets.length === 1)
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 2500)
    })
  }

  let sandbox
  if (phase === 'startup')
    clients.subscribe(observe)
  try {
    sandbox = await createSandbox({ maxConcurrentRuns: 1 })
    if (phase === 'run') {
      clients.subscribe(observe)
      let calls = 0
      const result = await sandbox.run({
        code: 'export default await count()',
        globals: { count: async () => ++calls },
      })
      expect(result.ok && result.exports.default).toBe(1)
      expect(calls).toBe(1)
    }
    expect(sockets).toHaveLength(2)
    expect(sockets[0]?.closed).toBe(true)
  } finally {
    clients.unsubscribe(observe)
    await sandbox?.dispose()
  }
  expect(sockets.every((socket) => socket.closed)).toBe(true)
}, 15_000)
