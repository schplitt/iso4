/**
 * Lets a plain Node run `src/`, for tests that need a host of their own: its
 * imports carry no `.ts`, and Node gives a JSON module no named exports.
 */

import { readFileSync } from 'node:fs'
import { registerHooks } from 'node:module'

const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'))

registerHooks({
  resolve(specifier, context, next) {
    if (specifier === '../package.json') {
      const url = `data:text/javascript,export const version = ${JSON.stringify(version)}`
      return { url, format: 'module', importAttributes: {}, shortCircuit: true }
    }
    if (!specifier.startsWith('.') || /\.(?:ts|mjs)$/.test(specifier))
      return next(specifier, context)
    return next(`${specifier.replace(/\.js$/, '')}.ts`, context)
  },
})
