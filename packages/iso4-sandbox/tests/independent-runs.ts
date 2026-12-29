import { setTimeout as delay } from 'node:timers/promises'
import { expect } from 'vitest'
import type { Sandbox } from '../src/types.js'

const cpuWaitMessage = 'the oldest waiting turn has waited over 20ms for a CPU; nothing ran, retry when load falls'

export async function expectIndependentRuns(runtime: Pick<Sandbox, 'run'>, count: number): Promise<void> {
  const values = Array.from({ length: count }, (_, index) => index + 1)
  const outcomes = await Promise.allSettled(values.map(async (value) => {
    const code = `export default ${value}`
    let result = await runtime.run({ code })
    for (let retry = 0; retry < 2 && !result.ok && result.error.code === 'ERR_CAPACITY_CPU' && result.error.message === cpuWaitMessage; retry++) {
      await delay(25)
      result = await runtime.run({ code })
    }

    expect(result, result.ok ? undefined : `run ${value}: ${result.error.code}: ${result.error.message}`)
      .toMatchObject({ ok: true, exports: { default: value } })
  }))

  const failure = outcomes.find((outcome) => outcome.status === 'rejected')
  if (failure)
    throw failure.reason
}
