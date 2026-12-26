import { existsSync } from 'node:fs'
import { resolve } from 'node:path'
import process from 'node:process'
import { fileURLToPath } from 'node:url'

import { HandshakeError } from './client'
import { VERSION } from './ipc'
import type { SandboxOptions } from './types'

export function resolveRuntimeBinary(options: SandboxOptions = {}): string {
  if (options.binaryPath) {
    // Fixed now: a later start must not depend on the working directory of
    // that time. A bare name is looked up on the PATH.
    return options.binaryPath.includes('/') ? resolve(options.binaryPath) : options.binaryPath
  }
  return resolveProgram('iso4-v8', '\n\nor pass SandboxOptions.binaryPath.')
}

/**
 * The program that keeps the sandbox process. `binaryPath` does not name it.
 */
export function resolveSupervisorBinary(): string {
  return resolveProgram('iso4-supervisor', '')
}

function resolveProgram(name: string, otherwise: string): string {
  const packageName = platformPackageName()
  let path: string
  try {
    path = fileURLToPath(import.meta.resolve(`${packageName}/bin/${name}`))
  } catch (error) {
    if ((error as { code?: string }).code === 'ERR_PACKAGE_PATH_NOT_EXPORTED') {
      throw new HandshakeError(
        `version mismatch: @iso4/sandbox is ${VERSION}, and the installed ${packageName} has no ${name}. `
        + 'Install @iso4/sandbox and @iso4/v8-* at the same version.',
        'ERR_VERSION_MISMATCH',
      )
    }
    throw new Error(
      `Missing iso4-v8 binary package for ${process.platform}/${process.arch}: `
      + `${packageName}. Install it with:\n\n`
      + `  npm install ${packageName}${otherwise}`,
    )
  }

  if (!existsSync(path)) {
    throw new Error(
      `The iso4-v8 binary package ${packageName} is installed, `
      + `but its program ${name} was not found at ${path}.`,
    )
  }
  return path
}

function platformPackageName(): string {
  if (process.platform === 'darwin' && process.arch === 'arm64')
    return '@iso4/v8-darwin-arm64'
  if (process.platform === 'linux' && process.arch === 'arm64')
    return '@iso4/v8-linux-arm64-gnu'
  if (process.platform === 'linux' && process.arch === 'x64')
    return '@iso4/v8-linux-x64-gnu'

  throw new Error(
    `Unsupported platform: ${process.platform}/${process.arch}. `
    + '@iso4/sandbox supports darwin/arm64, linux/arm64, and linux/x64.',
  )
}
