import { setTimeout as delay } from 'node:timers/promises'
import { expect } from 'vitest'
import type { CallResult, RunResult, Sandbox } from '../src/types.js'

const cpuWaitMessage = 'the oldest waiting turn has waited over 20ms for a CPU; nothing ran, retry when load falls'

export async function expectConcurrentResults<T>(
  inputs: readonly T[],
  run: (input: T) => Promise<RunResult | CallResult>,
  expected: (input: T) => { value: unknown } | { exports: { default: unknown } },
): Promise<void> {
  const outcomes = await Promise.allSettled(inputs.map(async (input, index) => {
    let result = await run(input)
    for (let retry = 0; retry < 2 && !result.ok && result.error.code === 'ERR_CAPACITY_CPU' && result.error.message === cpuWaitMessage; retry++) {
      await delay(25)
      result = await run(input)
    }

    expect(result, result.ok ? undefined : `run ${index + 1}: ${result.error.code}: ${result.error.message}`)
      .toMatchObject({ ...expected(input), ok: true })
  }))

  const failure = outcomes.find((outcome) => outcome.status === 'rejected')
  if (failure)
    throw failure.reason
}

export async function expectIndependentRuns(runtime: Pick<Sandbox, 'run'>, count: number): Promise<void> {
  await expectConcurrentResults(
    Array.from({ length: count }, (_, index) => index + 1),
    (value) => runtime.run({ code: `export default ${value}` }),
    (value) => ({ exports: { default: value } }),
  )
}
