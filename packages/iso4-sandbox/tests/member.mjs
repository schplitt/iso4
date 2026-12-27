/**
 * The program side of `apps.ts`: a process or a thread of an app, which does
 * what the test sends it.
 */

import './ts-hooks.mjs'
import cluster from 'node:cluster'
import * as fs from 'node:fs'
import { createConnection } from 'node:net'
import process from 'node:process'
import { createInterface } from 'node:readline'
import { runInThisContext } from 'node:vm'
import { Worker, isMainThread, threadId, workerData } from 'node:worker_threads'

const { createSandbox } = await import('../src/index.ts')

const label = isMainThread ? process.env.LABEL ?? 'main' : workerData

/**
 * What the functions of the test get.
 */
const member = {
  label,
  cluster,
  process,
  fs,
  createSandbox,
  sandbox: undefined,
  prefix: undefined,
  // Whatever a test keeps between two of its functions.
  kept: {},

  fork(name, env = {}) {
    cluster.fork({ ...env, LABEL: name })
  },

  thread(name) {
    // eslint-disable-next-line no-new
    new Worker(process.argv[1], { workerData: name })
  },

  /**
   * Create a sandbox, and say which process it uses.
   * @param options
   */
  async join(options) {
    member.sandbox = await createSandbox(options)
    return member.sandbox.processes.process.pid
  },

  async leave() {
    await member.sandbox.dispose()
  },

  exit() {
    process.exit()
  },

  async prepare(options) {
    member.prefix = await member.sandbox.prepare(options)
  },

  /**
   * The value of one call, or its error thrown.
   * @param name
   * @param args
   */
  async call(name, ...args) {
    const result = await member.prefix.call({ export: name, args })
    if (!result.ok)
      throw Object.assign(new Error(result.error.message), { code: result.error.code })
    return result.value
  },

  /**
   * Call `count` one after another until `quiet()`.
   */
  traffic() {
    const traffic = { on: true, values: [], failures: [], over: undefined }
    member.kept.traffic = traffic
    traffic.over = (async () => {
      while (traffic.on) {
        try {
          traffic.values.push(await member.call('count'))
        } catch (error) {
          traffic.failures.push(`${error.code}: ${error.message}`)
        }
      }
    })()
  },

  async quiet() {
    const { traffic } = member.kept
    traffic.on = false
    await traffic.over
    return { values: traffic.values, failures: traffic.failures }
  },
}

const socket = createConnection(process.env.APP_CONTROL)
// The test is over, or has failed.
socket.once('close', () => process.exit())
socket.on('error', () => {})
const say = (message) => socket.write(`${JSON.stringify(message)}\n`)

const lines = createInterface({ input: socket })
lines.on('error', () => {})
lines.on('line', async (line) => {
  const { id, code, arg } = JSON.parse(line)
  try {
    say({ id, value: await runInThisContext(`(${code})`)(member, arg) })
  } catch (error) {
    const { name, message, code: errorCode } = error
    say({ id, error: { name, message, code: errorCode } })
  }
})

say({ app: process.env.APP_NAME, label, pid: process.pid, threadId })
