// No package exports these types yet, and there is only this one copy of them.
import type { EnvDatabase } from '../../../packages/iso4-sandbox/src/env-db'

declare const env: { db: EnvDatabase }

export const db: EnvDatabase = env.db

/**
 * How `crates/server/tests/orm.rs` finds the result of a run.
 * @param value
 */
export function answer(value: unknown): string {
  return `<<${JSON.stringify(value)}>>`
}
