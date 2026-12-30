import { createSandbox } from '../src/index.js'
import type { Sandbox, SandboxOptions } from '../src/index.js'

/**
 * `createSandbox()`, tried again when a busy machine did not open the
 * socket of the process within its 5 seconds.
 * @param options
 */
export async function startSandbox(options?: SandboxOptions): Promise<Sandbox> {
  for (let tries = 1; ; tries++) {
    try {
      return await createSandbox(options)
    } catch (error) {
      if (tries === 4 || !(error as Error).message.includes('socket not available after'))
        throw error
    }
  }
}
