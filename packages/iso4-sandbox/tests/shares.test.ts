/**
 * Several sandbox objects on one process: how many runs each may have in
 * flight, and which numbers of `stats()` are its own.
 */

import { randomBytes } from 'node:crypto'
import { afterEach, describe, expect, test, vi } from 'vitest'
import { RuntimeIpcClient } from '../src/client'
import type { RuntimeIpcClientOptions } from '../src/client'
import { createSandbox } from '../src/index.js'
import type { Sandbox, SandboxOptions } from '../src/index.js'
import { MEMBER_LEN } from '../src/ipc'
import { DESCRIPTOR_TOKEN_LEN } from '../src/web-codec'

afterEach(() => vi.restoreAllMocks())

/**
 * A sandbox, and every connection it opened with its options.
 * @param options
 */
async function watched(options?: SandboxOptions): Promise<{ sandbox: Sandbox, opened: { options: RuntimeIpcClientOptions, client: RuntimeIpcClient }[] }> {
  const opened: { options: RuntimeIpcClientOptions, client: RuntimeIpcClient }[] = []
  const real = RuntimeIpcClient.connect
  vi.spyOn(RuntimeIpcClient, 'connect').mockImplementation(async (options) => {
    const client = await real.call(RuntimeIpcClient, options)
    opened.push({ options, client })
    return client
  })
  const sandbox = await createSandbox(options)
  // Its first connection.
  await sandbox.stats()
  return { sandbox, opened }
}

/**
 * Another sandbox object on the same process.
 * @param socketPath
 */
function join(socketPath: string): Promise<RuntimeIpcClient> {
  return RuntimeIpcClient.connect({
    socketPath,
    descriptorToken: randomBytes(DESCRIPTOR_TOKEN_LEN),
    member: randomBytes(MEMBER_LEN),
  })
}

async function limitOf(sandbox: Sandbox): Promise<number> {
  return (await sandbox.stats()).slotLimit
}

describe('several sandboxes on one process', () => {
  test('an idle sandbox is told its part, and the whole number again', async () => {
    const { sandbox, opened } = await watched()
    await using _ = sandbox
    const whole = await limitOf(sandbox)
    const other = await join(opened[0]!.options.socketPath)
    await vi.waitFor(async () => expect(await limitOf(sandbox)).toBe(Math.max(1, Math.floor(whole / 2))))
    await other.dispose()
    await vi.waitFor(async () => expect(await limitOf(sandbox)).toBe(whole))
  })

  test('while they share, the number of a Result does not count', async () => {
    const { sandbox, opened } = await watched()
    await using _ = sandbox
    const { onSlotLimit, onSlotAllowance, pinned } = opened[0]!.options
    expect(pinned).toBe(false)
    onSlotAllowance!(9)
    expect(await limitOf(sandbox)).toBe(9)
    onSlotLimit!(7, true)
    onSlotAllowance!(9)
    expect(await limitOf(sandbox)).toBe(7)
    onSlotLimit!(5, false)
    expect(await limitOf(sandbox)).toBe(5)
    onSlotAllowance!(9)
    expect(await limitOf(sandbox)).toBe(9)
  })

  test('after all its connections ended a sandbox goes by its Results again', async () => {
    const { sandbox, opened } = await watched()
    await using _ = sandbox
    opened[0]!.options.onSlotLimit!(7, true)
    await opened[0]!.client.dispose()
    // The runtime forgot this sandbox, and does not tell it that it is alone.
    await sandbox.stats()
    expect(opened).toHaveLength(2)
    opened[1]!.options.onSlotAllowance!(9)
    expect(await limitOf(sandbox)).toBe(9)
  })

  test('maxConcurrentRuns stays as it is set', async () => {
    const { sandbox, opened } = await watched({ maxConcurrentRuns: 3 })
    await using _ = sandbox
    const { onSlotLimit, onSlotAllowance, pinned, socketPath } = opened[0]!.options
    expect([pinned, onSlotLimit, onSlotAllowance]).toEqual([true, undefined, undefined])
    const other = await join(socketPath)
    expect((await sandbox.run({ code: 'export default 1' })).ok).toBe(true)
    expect(await limitOf(sandbox)).toBe(3)
    await other.dispose()
  })

  test('activeRuns counts the own runs only', async () => {
    const { sandbox, opened } = await watched()
    await using _ = sandbox
    const other = await join(opened[0]!.options.socketPath)
    const started = Promise.withResolvers<void>()
    const run = other.runRawCode('await mark(); export default 1', {
      globals: [{ kind: 'bridge', name: 'mark' }],
      dispatch: {
        mark: () => {
          started.resolve()
          return new Promise(() => {})
        },
      },
    })
    run.catch(() => {})
    await started.promise
    expect((await other.stats()).activeRuns).toBe(1)
    expect((await sandbox.stats()).activeRuns).toBe(0)
    await other.dispose()
  })
})
