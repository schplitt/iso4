import type { Socket } from 'node:net'
import { execFileSync } from 'node:child_process'
import process from 'node:process'
import { join } from 'node:path'
import { expect, vi } from 'vitest'
import type { RuntimeIpcClient } from '../src/client.js'
import type { Sandbox } from '../src/index.js'

/**
 * The sandbox process, as a test reaches it.
 */
export interface SandboxProcess {
  pid: number
  kill: (signal: 'SIGKILL' | 'SIGSTOP' | 'SIGCONT') => void
  running: () => boolean
}

interface Runtime {
  pid: number
  socket: string
  dir: { path: string }
  connections: {
    connect: () => Promise<RuntimeIpcClient>
    connections: { client: RuntimeIpcClient }[]
  }
}

function runtimeOf(sandbox: Sandbox): Runtime {
  return (sandbox as unknown as { processes: { process: Runtime } }).processes.process
}

export function processOf(sandbox: Sandbox): SandboxProcess {
  const { pid } = runtimeOf(sandbox)
  return {
    pid,
    kill: (signal) => {
      try {
        process.kill(pid, signal)
      } catch {
        // Already gone.
      }
    },
    running: () => {
      try {
        return process.kill(pid, 0)
      } catch {
        return false
      }
    },
  }
}

/**
 * The supervisor of the pool directory that holds this socket.
 * @param socketPath
 */
export function supervisorOf(socketPath: string): number {
  const pool = join(socketPath, '../..')
  const lines = execFileSync('ps', ['-axww', '-o', 'pid=,args='], { encoding: 'utf8' }).split('\n')
  const line = lines.find((entry) => entry.includes(` --dir ${pool} `))
  expect(line).toBeDefined()
  return Number.parseInt(line!, 10)
}

export function supervisorPid(sandbox: Sandbox): number {
  return supervisorOf(socketPathOf(sandbox))
}

/**
 * By the directory's path, which other processes and the tests can use too.
 * @param sandbox
 */
export function socketPathOf(sandbox: Sandbox): string {
  const { dir, socket } = runtimeOf(sandbox)
  return join(dir.path, socket)
}

/**
 * The connections runs share; `connect` can be replaced.
 * @param sandbox
 */
export function connectionsOf(sandbox: Sandbox): Runtime['connections'] {
  return runtimeOf(sandbox).connections
}

export function clientsOf(sandbox: Sandbox): { socket: Socket, usable: boolean }[] {
  return connectionsOf(sandbox).connections.map(({ client }) => client as unknown as { socket: Socket, usable: boolean })
}

/**
 * Stop the process and wait until it no longer runs: the signal takes a
 * moment, and until then it still answers.
 * @param proc
 */
export async function paused(proc: SandboxProcess): Promise<void> {
  proc.kill('SIGSTOP')
  await vi.waitFor(() => {
    expect(execFileSync('ps', ['-o', 'state=', '-p', String(proc.pid)], { encoding: 'utf8' })).toMatch(/^T/)
  }, { timeout: 5_000, interval: 5 })
  await new Promise((resolve) => {
    setTimeout(resolve, 20)
  })
}
