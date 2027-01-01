import { ChildProcess, spawn } from 'node:child_process'
import { createConnection } from 'node:net'
import type { Socket } from 'node:net'
import { Duplex } from 'node:stream'
import { setImmediate } from 'node:timers'
import { beforeEach, expect, test, vi } from 'vitest'
import { HandshakeError, RuntimeIpcClient } from '../src/client'
import { createSandbox } from '../src/index'
import { DESCRIPTOR_TOKEN_LEN } from '../src/web-codec'

vi.mock('node:net', async (original) => ({ ...await original<typeof import('node:net')>(), createConnection: vi.fn() }))
vi.mock('node:child_process', async (original) => ({ ...await original<typeof import('node:child_process')>(), spawn: vi.fn() }))

const options = { socketPath: 'runtime.sock', descriptorToken: new Uint8Array(DESCRIPTOR_TOKEN_LEN) }
const dial = vi.mocked(createConnection)

beforeEach(() => {
  dial.mockReset().mockImplementation(() => {
    throw new Error('unexpected dial')
  })
})

function hangup(event: 'end' | 'close'): Socket {
  const socket = new Duplex({
    read() {},
    write(_chunk, _encoding, done) {
      done()
    },
  })
  queueMicrotask(() => socket.emit('connect'))
  // Let the client start reading Hello. A missed event must fail before the timeout.
  setImmediate(() => {
    socket.emit(event)
    setImmediate(() => {
      if (!socket.destroyed)
        socket.destroy(new Error('still waiting for Hello'))
    })
  })
  return socket as Socket
}

test.each(['end', 'close'] as const)('a lone %s rejects the pending Hello read and two hangups stop dialing', async (event) => {
  dial.mockImplementationOnce(() => hangup(event)).mockImplementationOnce(() => hangup('end'))
  const error = await RuntimeIpcClient.connect(options).catch((e: unknown) => e)
  expect(dial).toHaveBeenCalledTimes(2)
  expect(error).toBeInstanceOf(HandshakeError)
  expect(error).toHaveProperty('cause.message', event === 'end' ? 'socket ended' : 'socket closed')
})

test.each(['EACCES', 'ECONNREFUSED'])('a retry dial fails with %s', async (code) => {
  const failure = Object.assign(new Error(code), { code })
  dial.mockImplementationOnce(() => hangup('end')).mockImplementationOnce(() => {
    throw failure
  })
  const connected = RuntimeIpcClient.connect(options)
  if (code === 'ECONNREFUSED')
    await expect(connected).rejects.toThrow('socket ended')
  else
    await expect(connected).rejects.toBe(failure)
  expect(dial).toHaveBeenCalledTimes(2)
})

test.each([
  { exitCode: 0, signalCode: null },
  { exitCode: null, signalCode: 'SIGTERM' },
])('startup does not redial after observing $exitCode / $signalCode', async (exit) => {
  const child = new ChildProcess()
  vi.mocked(spawn).mockReturnValueOnce(child)
  dial.mockImplementationOnce(() => {
    Object.assign(child, exit)
    return hangup('end')
  })
  await expect(createSandbox({ maxConcurrentRuns: 1 })).rejects.toThrow('socket ended')
  expect(dial).toHaveBeenCalledTimes(1)
})
