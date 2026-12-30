/**
 * Frame-payload decoders on the Rust → TS direction:
 * `decodeRunCompletionPayload`, `decodePrecompileResultPayload`, and
 * `decodeBridgeCallPayload` (`docs/protocol.md` §5.4 / §5.6).
 *
 * Every value slot is `u32 byteLength` + a V8 serialization blob, so the
 * fixtures below build known-good bytes with `serializeValue` — the same
 * encoder the Rust side's `blob::serialize_value` is byte-compatible with.
 *
 * The value codec itself is covered by `v8-codec.test.ts`.
 */

import { Buffer } from 'node:buffer'
import { describe, expect, test } from 'vitest'
import {
  PayloadDecodeError,
  decodeBridgeCallPayload,
  decodeImportKey,
  encodeImportKey,
  decodePrecompileResultPayload,
  decodeRunCompletionPayload,
  decodeStatsPayload,
} from '../src/ipc.js'
import { serializeValue } from '../src/v8-codec.js'
import type { RunErrorCode } from '../src/types.js'

// ── Test-only payload encoders (mirror of the Rust encoders in wire.rs) ─────

function u32(n: number): Buffer {
  const b = Buffer.allocUnsafe(4)
  b.writeUInt32BE(n, 0)
  return b
}

function optionalU64(n: number | undefined): Buffer {
  if (n === undefined)
    return Buffer.from([0])
  const b = Buffer.alloc(9)
  b[0] = 1
  b.writeBigUInt64BE(BigInt(n), 1)
  return b
}

function f64(n: number): Buffer {
  const b = Buffer.allocUnsafe(8)
  b.writeDoubleBE(n, 0)
  return b
}

function str(s: string): Buffer {
  const bytes = Buffer.from(s, 'utf8')
  return Buffer.concat([u32(bytes.byteLength), bytes])
}

function strList(items: readonly string[]): Buffer {
  return Buffer.concat([u32(items.length), ...items.map(str)])
}

/**
 * A value slot: `u32 byteLength` + blob.
 * @param value
 */
function valueSlot(value: unknown): Buffer {
  const blob = serializeValue(value)
  return Buffer.concat([u32(blob.byteLength), blob])
}

/**
 * An `Optional<value slot>`: presence byte, then the slot when set.
 * @param value
 * @param present
 */
function optionalValueSlot(value: unknown, present: boolean): Buffer {
  return present
    ? Buffer.concat([Buffer.from([1]), valueSlot(value)])
    : Buffer.from([0])
}

function optionalString(s: string | undefined): Buffer {
  return s === undefined ? Buffer.from([0]) : Buffer.concat([Buffer.from([1]), str(s)])
}

interface TestBridgeRecord {
  name: string
  startMs: number
  durationMs: number
  argBytes: number
  responseBytes: number
  callId: number
  outcome: number
}

function bridgeRecords(records: readonly TestBridgeRecord[]): Buffer {
  return Buffer.concat([
    u32(records.length),
    ...records.map((r) => Buffer.concat([
      str(r.name),
      f64(r.startMs),
      f64(r.durationMs),
      u32(r.argBytes),
      u32(r.responseBytes),
      u32(r.callId),
      Buffer.from([r.outcome]),
    ])),
  ])
}

interface SuccessSpec {
  ok: true
  /**
   * The runtime's concurrency allowance, carried by every completion.
   */
  slotAllowance?: number
  exports: unknown
  skippedExports?: readonly string[]
  stdout?: readonly string[]
  stderr?: readonly string[]
  durationMs?: number
  wallTimeMs?: number
  cpuTimeMs?: number
  bridgeCalls?: readonly TestBridgeRecord[]
  memoryBytes?: number
}

interface FailureSpec {
  ok: false
  /**
   * See {@link SuccessSpec.slotAllowance}.
   */
  slotAllowance?: number
  code: string
  name: string
  message: string
  stack?: string
  fields?: Record<string, unknown>
  /**
   * The ERR_INSTANCE_RESET extras: wire cause byte + culprit run id.
   */
  reset?: { causeByte: number, culpritRunId: number }
  /**
   * The prefix-stage byte: this failure broke the prefix.
   */
  prefixStage?: boolean
  /**
   * The ERR_PREFIX_BROKEN extra: the stored cold-start failure.
   */
  cause?: { code: string, name: string, message: string, stack?: string }
  stdout?: readonly string[]
  stderr?: readonly string[]
  durationMs?: number
  wallTimeMs?: number
  cpuTimeMs?: number
  bridgeCalls?: readonly TestBridgeRecord[]
  memoryBytes?: number
}

function encodeCompletionPayload(runId: number, spec: SuccessSpec | FailureSpec): Buffer {
  const tail = Buffer.concat([
    strList(spec.stdout ?? []),
    strList(spec.stderr ?? []),
    f64(spec.durationMs ?? 0),
    f64(spec.wallTimeMs ?? 0),
    f64(spec.cpuTimeMs ?? 0),
    bridgeRecords(spec.bridgeCalls ?? []),
    optionalU64(spec.memoryBytes), // Optional<u64> memoryBytes
  ])

  if (spec.ok) {
    return Buffer.concat([
      u32(runId),
      u32(spec.slotAllowance ?? 0), // slotAllowance
      Buffer.from([1, 1]), // ok = true, successPresent = 1
      valueSlot(spec.exports),
      strList(spec.skippedExports ?? []),
      tail,
      Buffer.from([0]), // backgroundPending = false
      Buffer.from([0]), // failurePresent = 0
    ])
  }

  return Buffer.concat([
    u32(runId),
    u32(spec.slotAllowance ?? 0), // slotAllowance
    Buffer.from([0, 0, 1]), // ok = false, successPresent = 0, failurePresent = 1
    str(spec.code),
    str(spec.name),
    str(spec.message),
    optionalString(spec.stack),
    optionalValueSlot(spec.fields, spec.fields !== undefined),
    spec.reset === undefined
      ? Buffer.from([0]) // reset info absent (only ERR_INSTANCE_RESET carries one)
      : Buffer.concat([
          Buffer.from([1, spec.reset.causeByte]),
          u32(spec.reset.culpritRunId),
        ]),
    Buffer.from([spec.prefixStage ? 1 : 0]),
    spec.cause === undefined
      ? Buffer.from([0]) // cause absent (only ERR_PREFIX_BROKEN carries one)
      : Buffer.concat([
          Buffer.from([1]),
          str(spec.cause.code),
          str(spec.cause.name),
          str(spec.cause.message),
          optionalString(spec.cause.stack),
        ]),
    tail,
  ])
}

function encodeBridgeCallPayload(
  callId: number,
  name: string | readonly string[],
  args: readonly unknown[],
  specifier?: string,
): Buffer {
  return Buffer.concat([
    u32(1), // runId — leads every run-scoped frame
    u32(callId),
    Buffer.from([specifier === undefined ? 0 : 1]), // targetKind
    optionalString(specifier),
    typeof name === 'string' ? str(name) : strList(name),
    valueSlot(args),
  ])
}

// ── decodeRunCompletionPayload — success ───────────────────────────────────

describe('decodeRunCompletionPayload — success', () => {
  test('basic success with default export', () => {
    const { runId, result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, { ok: true, exports: { default: 42 }, durationMs: 1.5 }),
    )
    expect(runId).toBe(0)
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.exports['default']).toBe(42)
    expect(result.stdout).toEqual([])
    expect(result.stderr).toEqual([])
    expect(result.durationMs).toBeCloseTo(1.5)
    expect(result.cpuTimeMs).toBe(0)
    expect(result.bridgeCalls).toEqual([])
  })

  test('default plus named exports arrive as one flat object', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: true,
        exports: { default: { ok: true }, count: 2, label: 'x' },
      }),
    )
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.exports).toEqual({ default: { ok: true }, count: 2, label: 'x' })
  })

  test('an empty module decodes to an empty exports object', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, { ok: true, exports: {} }),
    )
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.exports).toEqual({})
  })

  test('real instances survive the exports slot', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: true,
        exports: {
          when: new Date(1700000000000),
          bytes: new Uint8Array([1, 2]),
          big: 2n ** 70n,
        },
      }),
    )
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.exports['when']).toBeInstanceOf(Date)
    expect(result.exports['bytes']).toBeInstanceOf(Uint8Array)
    expect(result.exports['big']).toBe(2n ** 70n)
  })

  test('stdout and stderr lines are captured in order', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: true,
        exports: {},
        stdout: ['one', 'two'],
        stderr: ['warn'],
      }),
    )
    expect(result.stdout).toEqual(['one', 'two'])
    expect(result.stderr).toEqual(['warn'])
  })

  test('skipped export names decode alongside the exports', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: true,
        exports: { limits: { memoryMb: 64 } },
        skippedExports: ['default', 'helper'],
      }),
    )
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.skippedExports).toEqual(['default', 'helper'])
    expect(result.exports).toEqual({ limits: { memoryMb: 64 } })
  })

  test('no skipped exports decodes to an empty list', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, { ok: true, exports: {} }),
    )
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.skippedExports).toEqual([])
  })

  test('call mode decodes the value slot as the return value, not exports', () => {
    // The wire slot is identical — the host asked for a call, so the blob is
    // the function's return value, of any shape (here: not an object).
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, { ok: true, exports: 'hello from fetch' }),
      'call',
    )
    expect(result.ok).toBe(true)
    if (!result.ok)
      return
    expect(result.value).toBe('hello from fetch')
    expect('exports' in result).toBe(false)
  })

  test('call mode failures decode identically to run failures', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_CALL_TARGET_NOT_FOUND',
        name: 'Error',
        message: 'call export path "default.missing" does not resolve',
      }),
      'call',
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.code).toBe('ERR_CALL_TARGET_NOT_FOUND')
  })

  test('runId is echoed and durationMs preserved exactly', () => {
    const { runId, result } = decodeRunCompletionPayload(
      encodeCompletionPayload(4242, { ok: true, exports: {}, durationMs: 123.456 }),
    )
    expect(runId).toBe(4242)
    expect(result.durationMs).toBe(123.456)
  })

  test('cpuTimeMs and bridge call records decode on success and failure', () => {
    // Names arrive already resolved by the runtime — import calls carry their
    // `<specifier>.<path>` form, shims their public name. argBytes and
    // responseBytes are blob byte counts.
    const records: TestBridgeRecord[] = [
      {
        name: 'fetch',
        startMs: 0.5,
        durationMs: 2.25,
        argBytes: 180,
        responseBytes: 4096,
        callId: 7,
        outcome: 0,
      },
      {
        name: 'tools:search.query',
        startMs: 3,
        durationMs: 0.5,
        argBytes: 64,
        responseBytes: 0,
        callId: 8,
        outcome: 2,
      },
    ]
    const success = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: true,
        exports: {},
        durationMs: 5,
        cpuTimeMs: 1.25,
        bridgeCalls: records,
      }),
    )
    expect(success.result.cpuTimeMs).toBeCloseTo(1.25)
    expect(success.result.bridgeCalls).toEqual([
      { name: 'fetch', startMs: 0.5, durationMs: 2.25, argBytes: 180, responseBytes: 4096, ok: true },
      { name: 'tools:search.query', startMs: 3, durationMs: 0.5, argBytes: 64, responseBytes: 0, ok: false, reason: 'error' },
    ])

    const failure = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_BRIDGE_CALL_LIMIT_EXCEEDED',
        name: 'Error',
        message: 'limit',
        durationMs: 1,
        cpuTimeMs: 0.75,
        bridgeCalls: [{
          name: 'tool',
          startMs: 0.1,
          durationMs: 0,
          argBytes: 0,
          responseBytes: 0,
          callId: 0xFFFFFFFF,
          outcome: 1,
        }],
      }),
    )
    expect(failure.result.cpuTimeMs).toBeCloseTo(0.75)
    expect(failure.result.bridgeCalls).toHaveLength(1)
    expect(failure.result.bridgeCalls[0]).toMatchObject({ ok: false, reason: 'blocked' })
  })

  test('an unanswered record is dropped only when the client skipped its callId', () => {
    const records = [
      { name: 'a', startMs: 0, durationMs: 1, argBytes: 8, responseBytes: 0, callId: 41, outcome: 3 },
      { name: 'b', startMs: 0, durationMs: 1, argBytes: 8, responseBytes: 0, callId: 42, outcome: 3 },
    ]
    const plain = decodeRunCompletionPayload(
      encodeCompletionPayload(1, { ok: true, exports: {}, bridgeCalls: records }),
    )
    expect(plain.result.bridgeCalls.map((c) => (c.ok ? 'ok' : c.reason)))
      .toEqual(['unanswered', 'unanswered'])
    const marked = decodeRunCompletionPayload(
      encodeCompletionPayload(1, { ok: true, exports: {}, bridgeCalls: records }),
      undefined,
      new Set([42]),
    )
    expect(marked.result.bridgeCalls.map((c) => (c.ok ? 'ok' : c.reason)))
      .toEqual(['unanswered', 'dropped'])
  })

  test('an unknown outcome byte is a decode error', () => {
    expect(() => decodeRunCompletionPayload(
      encodeCompletionPayload(1, {
        ok: true,
        exports: {},
        bridgeCalls: [{ name: 'a', startMs: 0, durationMs: 0, argBytes: 0, responseBytes: 0, callId: 1, outcome: 9 }],
      }),
    )).toThrow(PayloadDecodeError)
  })
})

// ── decodeRunCompletionPayload — failure ───────────────────────────────────

describe('decodeRunCompletionPayload — failure', () => {
  test('syntax error with no stack', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'SyntaxError',
        message: 'bad syntax',
      }),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error).toEqual({
      code: 'ERR_USER_CODE',
      name: 'SyntaxError',
      message: 'bad syntax',
      stack: undefined,
      fields: undefined,
    })
  })

  test('runtime error with a stack trace', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'TypeError',
        message: 'boom',
        stack: 'TypeError: boom\n    at <iso4>:1:1',
      }),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.stack).toContain('at <iso4>:1:1')
  })

  test('logs produced before the throw are preserved', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'Error',
        message: 'x',
        stdout: ['before'],
        stderr: ['warned'],
      }),
    )
    expect(result.stdout).toEqual(['before'])
    expect(result.stderr).toEqual(['warned'])
  })

  test('error fields round-trip as a structured object', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'WorkflowSuspend',
        message: 'suspend',
        fields: { kind: 'waitForEvent', attempt: 2 },
      }),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.fields).toEqual({ kind: 'waitForEvent', attempt: 2 })
  })

  test('an absent fields slot decodes as undefined', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'Error',
        message: 'plain',
      }),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.fields).toBeUndefined()
  })

  test.each([
    'ERR_USER_CODE',
    'ERR_CPU_TIMEOUT',
    'ERR_WALL_TIMEOUT',
    'ERR_MEMORY_LIMIT',
    'ERR_MODULE_NOT_FOUND',
    'ERR_IMPORT',
    'ERR_EXPORT_NOT_SERIALIZABLE',
    'ERR_EXPORT_TOO_LARGE',
    'ERR_HOST_BRIDGE',
    'ERR_BRIDGE_PAYLOAD_TOO_LARGE',
    'ERR_BRIDGE_CALL_LIMIT_EXCEEDED',
    'ERR_UNDECLARED_BINDING',
    'ERR_RESERVED_NAME',
    'ERR_FROZEN_BINDING',
    'ERR_PREFIX_DISPOSED',
    'ERR_PREFIX_UNKNOWN',
    'ERR_ABORTED',
    'ERR_INTERNAL',
  ])('error code %s round-trips', (code) => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(0, { ok: false, code, name: 'Error', message: 'm' }),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.code).toBe(code as RunErrorCode)
  })
})

// ── decodeRunCompletionPayload — malformed input ───────────────────────────

describe('decodeRunCompletionPayload — errors', () => {
  test('empty buffer', () => {
    expect(() => decodeRunCompletionPayload(new Uint8Array())).toThrow(PayloadDecodeError)
  })

  test('truncated after runId', () => {
    expect(() => decodeRunCompletionPayload(u32(1))).toThrow(PayloadDecodeError)
  })

  test('truncated after the slot allowance', () => {
    expect(() => decodeRunCompletionPayload(Buffer.concat([u32(1), u32(0)])))
      .toThrow(PayloadDecodeError)
  })

  test('invalid bool byte in the ok field', () => {
    expect(() => decodeRunCompletionPayload(Buffer.concat([u32(0), u32(0), Buffer.from([0x02])])))
      .toThrow(/invalid bool byte/)
  })

  test('trailing bytes after the payload', () => {
    const buf = Buffer.concat([
      encodeCompletionPayload(0, { ok: true, exports: {} }),
      Buffer.from([0xDE, 0xAD]),
    ])
    expect(() => decodeRunCompletionPayload(buf)).toThrow(/trailing bytes/)
  })

  test('exports that do not decode to an object', () => {
    const buf = encodeCompletionPayload(0, { ok: true, exports: [1, 2, 3] })
    expect(() => decodeRunCompletionPayload(buf)).toThrow(/exports must decode to an object/)
  })

  test.each([
    ['a failure behind a success', { ok: true, exports: {} }, -1, [1, 2]],
    ['a success before a failure', { ok: false, code: 'E', name: 'N', message: 'm' }, 9, [1, 2]],
    ['a stack', { ok: false, code: 'E', name: 'N', message: 'm' }, 26, [2]],
    ['fields', { ok: false, code: 'E', name: 'N', message: 'm' }, 27, [2]],
    ['a stack of the cause', { ok: false, code: 'E', name: 'N', message: 'm', cause: { code: 'E', name: 'N', message: 'm' } }, 46, [2]],
  ] as const)('a marker for %s that is not allowed', (_what, spec, at, marks) => {
    const payload = encodeCompletionPayload(0, spec)
    const place = at < 0 ? payload.length + at : at
    expect(payload[place]).toBe(0)
    expect(() => decodeRunCompletionPayload(payload)).not.toThrow()
    for (const mark of marks) {
      payload[place] = mark
      expect(() => decodeRunCompletionPayload(payload)).toThrow(/present byte|invalid bool byte/)
    }
  })

  test.each([
    ['success', { ok: true, exports: {}, memoryBytes: 1 }, 11],
    ['failure', { ok: false, code: 'E', name: 'N', message: 'm', memoryBytes: 1 }, 9],
  ] as const)('a marker for the memory of a %s that is not allowed', (_what, spec, fromEnd) => {
    const payload = encodeCompletionPayload(0, spec)
    expect(payload[payload.length - fromEnd]).toBe(1)
    expect(decodeRunCompletionPayload(payload).result).toMatchObject({ memoryBytes: 1 })
    payload[payload.length - fromEnd] = 2
    expect(() => decodeRunCompletionPayload(payload)).toThrow(/invalid bool byte/)
  })

  test('a string that is no UTF-8', () => {
    const payload = encodeCompletionPayload(0, { ok: false, code: 'E', name: 'N', message: 'm' })
    payload[payload.indexOf('m')] = 0xFF
    expect(() => decodeRunCompletionPayload(payload)).toThrow(new PayloadDecodeError('invalid UTF-8 in a string'))
  })

  test.each(['exports', 'call', 'fields'] as const)('a value that cannot be rebuilt (%s) does not hide an unreadable rest', (kind) => {
    const whole = kind === 'fields'
      ? encodeCompletionPayload(0, { ok: false, code: 'ERR_RUNTIME', name: 'Error', message: 'no', fields: { a: 1 } })
      : encodeCompletionPayload(0, { ok: true, exports: { a: 1 } })
    // The first byte of the value: no format version starts like this.
    whole[whole.indexOf(serializeValue({ a: 1 }))] = 0
    const read = (buf: Uint8Array) => () => kind === 'call' ? decodeRunCompletionPayload(buf, 'call') : decodeRunCompletionPayload(buf)
    expect(read(whole)).toThrow()
    expect(read(whole)).not.toThrow(PayloadDecodeError)
    expect(read(whole.subarray(0, -1))).toThrow(PayloadDecodeError)
    expect(read(Buffer.concat([whole, Buffer.from([0])]))).toThrow(PayloadDecodeError)
  })
})

// ── decodePrecompileResultPayload ──────────────────────────────────────────

describe('decodePrecompileResultPayload', () => {
  function requestId(id: number): Buffer {
    const b = Buffer.alloc(4)
    b.writeUInt32BE(id, 0)
    return b
  }

  function encodeSuccess(id = 7): Buffer {
    return Buffer.concat([requestId(id), Buffer.from([1, 0])])
  }

  function encodeFailure(code: string, message: string, stack?: string): Buffer {
    return Buffer.concat([
      requestId(7),
      Buffer.from([0, 1]),
      str(code),
      str('SyntaxError'),
      str(message),
      optionalString(stack),
      Buffer.from([0]), // fields absent
      Buffer.from([0]), // reset info absent
      Buffer.from([0]), // run stage
      Buffer.from([0]), // cause absent
    ])
  }

  test('success decodes requestId and nothing else', () => {
    const result = decodePrecompileResultPayload(encodeSuccess(9))
    expect(result.ok).toBe(true)
    expect(result.requestId).toBe(9)
    expect(result).toEqual({ ok: true, requestId: 9 })
  })

  test('success with trailing bytes is rejected', () => {
    expect(() => decodePrecompileResultPayload(Buffer.concat([encodeSuccess(9), str('42')]))).toThrow()
  })

  test('failure decodes error fields', () => {
    const result = decodePrecompileResultPayload(
      encodeFailure('ERR_USER_CODE', 'bad syntax', 'at line 1'),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.code).toBe('ERR_USER_CODE')
    expect(result.error.message).toBe('bad syntax')
    expect(result.error.stack).toBe('at line 1')
  })

  test('failure without a stack', () => {
    const result = decodePrecompileResultPayload(encodeFailure('ERR_USER_CODE', 'boom'))
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.stack).toBeUndefined()
  })
})

// ── ERR_INSTANCE_RESET extras ──────────────────────────────────────────────

describe('decodeRunCompletionPayload — instance reset', () => {
  test('resetCause and culpritRunId decode onto the error', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(3, {
        ok: false,
        code: 'ERR_INSTANCE_RESET',
        name: 'Error',
        message: 'the shared instance was reset by a co-resident run',
        reset: { causeByte: 0, culpritRunId: 41 },
      }),
    )
    expect(result.ok).toBe(false)
    if (result.ok)
      return
    expect(result.error.code).toBe('ERR_INSTANCE_RESET')
    expect(result.error.resetCause).toBe('cpu')
    expect(result.error.culpritRunId).toBe(41)
  })

  test('every wire cause byte maps to its name (wall is byte 4, unsupported 5)', () => {
    // Mirrors wire.rs `reset_cause_byte`: cpu=0 memory=1 abort=2 internal=3
    // wall=4 unsupported=5 — NOT the Rust enum's declaration order.
    const causes = ['cpu', 'memory', 'abort', 'internal', 'wall', 'unsupported'] as const
    causes.forEach((expected, byte) => {
      const { result } = decodeRunCompletionPayload(
        encodeCompletionPayload(1, {
          ok: false,
          code: 'ERR_INSTANCE_RESET',
          name: 'Error',
          message: 'reset',
          reset: { causeByte: byte, culpritRunId: 7 },
        }),
      )
      if (result.ok)
        return expect.unreachable('failure payload decoded as success')
      expect(result.error.resetCause).toBe(expected)
    })
  })

  test('an unknown cause byte is a decode error, not a silent mislabel', () => {
    expect(() =>
      decodeRunCompletionPayload(
        encodeCompletionPayload(1, {
          ok: false,
          code: 'ERR_INSTANCE_RESET',
          name: 'Error',
          message: 'reset',
          reset: { causeByte: 9, culpritRunId: 7 },
        }),
      )).toThrow(/invalid instance-reset cause/)
  })

  test('plain failures carry no reset properties', () => {
    const { result } = decodeRunCompletionPayload(
      encodeCompletionPayload(1, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'Error',
        message: 'boom',
      }),
    )
    if (result.ok)
      return expect.unreachable('failure payload decoded as success')
    expect(result.error.resetCause).toBeUndefined()
    expect(result.error.culpritRunId).toBeUndefined()
    expect(result.error.stage).toBeUndefined()
  })
})

// ── Broken-prefix extras ───────────────────────────────────────────────────

describe('decodeRunCompletionPayload — broken prefix', () => {
  test('the prefix-stage byte decodes to stage: "prefix"', () => {
    const decoded = decodeRunCompletionPayload(
      encodeCompletionPayload(1, {
        ok: false,
        code: 'ERR_USER_CODE',
        name: 'SyntaxError',
        message: 'Unexpected token',
        prefixStage: true,
      }),
    )
    if (decoded.result.ok)
      return expect.unreachable('failure payload decoded as success')
    expect(decoded.result.error.stage).toBe('prefix')
    expect(decoded.prefixCause).toBeUndefined()
  })

  test('an ERR_PREFIX_BROKEN refusal carries the stored failure as prefixCause', () => {
    const decoded = decodeRunCompletionPayload(
      encodeCompletionPayload(1, {
        ok: false,
        code: 'ERR_PREFIX_BROKEN',
        name: 'Error',
        message: 'prefix is broken',
        cause: { code: 'ERR_MODULE_NOT_FOUND', name: 'Error', message: 'Cannot find module', stack: 'at <prefix>:1' },
      }),
    )
    if (decoded.result.ok)
      return expect.unreachable('failure payload decoded as success')
    expect(decoded.result.error.stage).toBeUndefined()
    expect(decoded.prefixCause).toEqual({ code: 'ERR_MODULE_NOT_FOUND', name: 'Error', message: 'Cannot find module', stack: 'at <prefix>:1' })
  })

  test('an invalid prefix-stage byte is a decode error', () => {
    const buf = encodeCompletionPayload(1, { ok: false, code: 'ERR_USER_CODE', name: 'Error', message: 'x' })
    // The stage byte follows the reset presence byte (0); find it from the tail.
    const stageOffset = buf.length - (4 + 4 + 8 + 8 + 8 + 4 + 1) - 2
    buf[stageOffset] = 7
    expect(() => decodeRunCompletionPayload(buf)).toThrow(/invalid prefix-stage byte/)
  })
})

// ── decodeBridgeCallPayload ────────────────────────────────────────────────

describe('decodeBridgeCallPayload', () => {
  test('the whole argument list arrives in one blob and is spread', () => {
    const call = decodeBridgeCallPayload(
      encodeBridgeCallPayload(7, 'greet', ['world', 42, { deep: true }]),
    )
    expect(call).toEqual({
      runId: 1,
      callId: 7,
      target: { targetKind: 0, exportName: 'greet' },
      args: ['world', 42, { deep: true }],
    })
  })

  test('no arguments decodes to an empty list', () => {
    const call = decodeBridgeCallPayload(encodeBridgeCallPayload(0, 'ping', []))
    expect(call.args).toEqual([])
  })

  test('an import target carries its specifier and leaf path segments', () => {
    const call = decodeBridgeCallPayload(
      encodeBridgeCallPayload(1, ['a.b', 'inner'], [1], 'tools:search'),
    )
    expect(call.target).toEqual({ targetKind: 1, key: encodeImportKey('tools:search', ['a.b', 'inner']) })
    expect(call.target.targetKind === 1 && decodeImportKey(call.target.key)).toEqual({ specifier: 'tools:search', path: ['a.b', 'inner'] })
  })

  test('the import key covers exactly the specifier and path bytes', () => {
    const call = decodeBridgeCallPayload(encodeBridgeCallPayload(1, ['é', ''], [1], 'tools:ü'))
    expect(call.target).toEqual({ targetKind: 1, key: Buffer.concat([str('tools:ü'), strList(['é', ''])]).toString('latin1') })
  })

  test('rejects a specifier on a global target and its absence on an import target', () => {
    const imp = Buffer.concat([u32(1), u32(0), Buffer.from([1, 0]), strList(['f']), valueSlot([])])
    expect(() => decodeBridgeCallPayload(imp)).toThrow(/present exactly for an import target/)
    const glob = Buffer.concat([u32(1), u32(0), Buffer.from([0, 1]), str('s'), str('f'), valueSlot([])])
    expect(() => decodeBridgeCallPayload(glob)).toThrow(/present exactly for an import target/)
  })

  test('rejects an import path whose segment runs past the payload', () => {
    const buf = Buffer.concat([u32(1), u32(0), Buffer.from([1, 1]), str('s'), u32(1), u32(99), Buffer.from('ab')])
    expect(() => decodeBridgeCallPayload(buf)).toThrow(/unexpected end of payload/)
  })

  test('arguments sharing one object keep their identity', () => {
    const shared = { x: 1 }
    const call = decodeBridgeCallPayload(encodeBridgeCallPayload(0, 'f', [shared, shared]))
    expect(call.args[0]).toBe(call.args[1])
  })

  test('rejects an args blob that does not hold an array', () => {
    const buf = Buffer.concat([
      u32(1),
      u32(0),
      Buffer.from([0, 0]),
      str('f'),
      valueSlot({ notAnArray: true }),
    ])
    expect(() => decodeBridgeCallPayload(buf)).toThrow(/must decode to an array/)
  })

  test('rejects an invalid targetKind', () => {
    const buf = Buffer.concat([u32(1), u32(0), Buffer.from([9, 0]), str('f'), valueSlot([])])
    expect(() => decodeBridgeCallPayload(buf)).toThrow(/invalid bridge targetKind/)
  })
})

describe('decodeBridgeCallPayload — arrays with holes', () => {
  function holey(): unknown[] {
    const a: unknown[] = []
    a.length = 2 ** 32 - 1
    return a
  }

  test.each<[string, () => unknown]>([
    ['a huge-length empty array', holey],
    // eslint-disable-next-line no-sparse-arrays
    ['a literal [1, , 3]', () => [1, , 3]],
    ['an array with a deleted element', () => {
      const a: unknown[] = [1, 2, 3]
      delete a[1]
      return a
    }],
    ['a hole inside a plain object', () => ({ list: holey() })],
    ['a hole inside a Map value', () => new Map([['k', holey()]])],
    ['a hole inside a Map key', () => new Map([[holey(), 1]])],
    ['a hole inside a Set', () => new Set([holey()])],
    ['a hole as Error.cause', () => new Error('x', { cause: holey() })],
    ['a hole three levels down', () => [{ m: new Map([['s', new Set([{ a: holey() }])]]) }]],
    ['a hole under a named property of an array', () => Object.assign([1, 2, 3], { foo: holey() })],
  ])('refuses %s', (_name, make) => {
    expect(() => decodeBridgeCallPayload(encodeBridgeCallPayload(0, 'f', [make()])))
      .toThrow(/bridge call argument contains an array with holes/)
  })

  test('refuses many huge sparse arrays in one small payload via the byte budget', () => {
    const arrays = Array.from({ length: 1000 }, () => {
      const a: unknown[] = []
      a.length = 1e8
      return a
    })
    const buf = encodeBridgeCallPayload(0, 'f', arrays)
    expect(buf.byteLength).toBeLessThan(32 * 1024)
    const start = performance.now()
    expect(() => decodeBridgeCallPayload(buf)).toThrow(/array with holes/)
    expect(performance.now() - start).toBeLessThan(100)
  })

  test.each<[string, () => unknown]>([
    ['an array with a named property', () => Object.assign([1, 2, 3], { foo: 'x' })],
    ['an array with a named property holding a dense array', () => Object.assign([1, 2, 3], { foo: [4, 5] })],
    ['a fully filled new Array(n)', () => {
      const a = Array.from<number>({ length: 3 })
      a[0] = 0
      a[1] = 1
      a[2] = 2
      return a
    }],
    ['a dense array of undefined', () => [undefined, undefined, 1]],
    ['dense arrays nested in Map, Set and object', () => ({ m: new Map([[[1], [2]]]), s: new Set([[3]]), o: { l: [4, [5]] } })],
    ['typed arrays, ArrayBuffer and DataView', () => [new Uint8Array([1, 2]), new ArrayBuffer(8), new DataView(new ArrayBuffer(4)), new Float64Array(2)]],
    ['Date, RegExp and an Error without a cause', () => [new Date(0), /x/g, new Error('e')]],
    ['boxed String, Number and Boolean', () => [Object('abc'), Object(1), Object(true)]],
    ['one dense array referenced twice', () => {
      const d = [1, 2, 3]
      return [d, d]
    }],
  ])('accepts %s', (_name, make) => {
    expect(decodeBridgeCallPayload(encodeBridgeCallPayload(0, 'f', [make()])).args).toHaveLength(1)
  })

  test('accepts a cyclic structure', () => {
    const o: { arr: unknown[], self?: unknown } = { arr: [1, 2] }
    o.self = o
    o.arr.push(o.arr)
    const call = decodeBridgeCallPayload(encodeBridgeCallPayload(0, 'f', [o, o]))
    expect((call.args[0] as typeof o).self).toBe(call.args[0])
  })

  test('accepts a large dense array of several MiB', () => {
    const big = Array.from({ length: 400_000 }, (_, i) => i * 1.5)
    const buf = encodeBridgeCallPayload(0, 'f', [big])
    expect(buf.byteLength).toBeGreaterThan(3 * 1024 * 1024)
    expect((decodeBridgeCallPayload(buf).args[0] as number[]).length).toBe(400_000)
  })
})

describe('decodeStatsPayload (protocol.md §5.7)', () => {
  function u64(n: number): Buffer {
    const b = Buffer.alloc(8)
    b.writeBigUInt64BE(BigInt(n), 0)
    return b
  }

  // Mirror of the Rust `encode_stats_payload` in wire.rs.
  function encodeStatsPayload(stats: {
    oneoffRunning: number
    warmBusy: number
    warmRuns: number
    warmIdle: number
    idleMemoryBytes: number
    warmBudgetBytes: number
    rssBytes: number
    hardLineBytes: number
    underPressure: boolean
    prefixes: { prefixId: string, idle: number, busy: number }[]
  }): Buffer {
    return Buffer.concat([
      u32(stats.oneoffRunning),
      u32(stats.warmBusy),
      u32(stats.warmRuns),
      u32(stats.warmIdle),
      u64(stats.idleMemoryBytes),
      u64(stats.warmBudgetBytes),
      u64(stats.rssBytes),
      u64(stats.hardLineBytes),
      Buffer.from([stats.underPressure ? 1 : 0]),
      u32(stats.prefixes.length),
      ...stats.prefixes.map((p) => Buffer.concat([str(p.prefixId), u32(p.idle), u32(p.busy)])),
    ])
  }

  test('round-trips a snapshot with multiple prefixes', () => {
    const snapshot = {
      oneoffRunning: 1,
      warmBusy: 2,
      warmRuns: 2,
      warmIdle: 3,
      idleMemoryBytes: 5_000_000_000, // above u32 — exercises the u64 read
      warmBudgetBytes: 7_000_000_000, // also above u32
      rssBytes: 6_000_000_000, // also above u32
      hardLineBytes: 9_000_000_000,
      underPressure: true,
      prefixes: [
        { prefixId: '0', idle: 2, busy: 1 },
        { prefixId: '1', idle: 1, busy: 1 },
      ],
    }
    expect(decodeStatsPayload(encodeStatsPayload(snapshot))).toEqual(snapshot)
  })

  test('round-trips an empty registry', () => {
    const snapshot = {
      oneoffRunning: 0,
      warmBusy: 0,
      warmRuns: 0,
      warmIdle: 0,
      idleMemoryBytes: 0,
      warmBudgetBytes: 0,
      rssBytes: 0,
      hardLineBytes: 0,
      underPressure: false,
      prefixes: [],
    }
    expect(decodeStatsPayload(encodeStatsPayload(snapshot))).toEqual(snapshot)
  })

  test('rejects truncated and trailing-byte payloads', () => {
    const good = encodeStatsPayload({
      oneoffRunning: 0,
      warmBusy: 0,
      warmRuns: 0,
      warmIdle: 1,
      idleMemoryBytes: 42,
      warmBudgetBytes: 42,
      rssBytes: 42,
      hardLineBytes: 42,
      underPressure: false,
      prefixes: [{ prefixId: '0', idle: 1, busy: 0 }],
    })
    expect(() => decodeStatsPayload(good.subarray(0, good.byteLength - 2)))
      .toThrow(PayloadDecodeError)
    expect(() => decodeStatsPayload(Buffer.concat([good, Buffer.from([0])])))
      .toThrow(PayloadDecodeError)
  })

  test('rejects an invalid latch byte and an unsafe u64', () => {
    const good = encodeStatsPayload({
      oneoffRunning: 0,
      warmBusy: 0,
      warmRuns: 0,
      warmIdle: 0,
      idleMemoryBytes: 0,
      warmBudgetBytes: 0,
      rssBytes: 0,
      hardLineBytes: 0,
      underPressure: false,
      prefixes: [],
    })
    // underPressure sits after 4×u32 + 4×u64 = offset 48. Any byte other
    // than 0/1 there means the frame is misaligned — must fail loudly, not
    // decode as `false`.
    const badLatch = Buffer.from(good)
    badLatch[4 * 4 + 4 * 8] = 2
    expect(() => decodeStatsPayload(badLatch)).toThrow(PayloadDecodeError)

    // A u64 above 2^53-1 is no real byte count; Number() would silently
    // round it. rssBytes sits after 4×u32 + 2×u64.
    const badU64 = Buffer.from(good)
    badU64.writeBigUInt64BE(2n ** 60n, 4 * 4 + 2 * 8)
    expect(() => decodeStatsPayload(badU64)).toThrow(PayloadDecodeError)
  })
})
