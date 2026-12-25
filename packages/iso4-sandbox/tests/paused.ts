import { execFileSync } from 'node:child_process'
import type { ChildProcess } from 'node:child_process'
import { expect, vi } from 'vitest'

/**
 * Stop the process and wait until it no longer runs: the signal takes a
 * moment, and until then it still answers.
 * @param proc
 */
export async function paused(proc: ChildProcess): Promise<void> {
  proc.kill('SIGSTOP')
  await vi.waitFor(() => {
    expect(execFileSync('ps', ['-o', 'state=', '-p', String(proc.pid)], { encoding: 'utf8' })).toMatch(/^T/)
  }, { timeout: 5_000, interval: 5 })
  await new Promise((resolve) => {
    setTimeout(resolve, 20)
  })
}
