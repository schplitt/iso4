# iso4 Wire Protocol

Communication between the TypeScript host (`@iso4/sandbox`) and the Rust V8
binary (`iso4-v8`) happens over a Unix domain socket using length-prefixed
binary frames. The frame envelope is small and stable; **every JavaScript
value** inside a payload travels as a V8 serialization blob (§4).

Two planes, deliberately separated:

- **Control plane** — callIds, export names, specifiers, prefix ids, limits,
  error codes/names/messages. Plain integers and length-prefixed strings, so
  either side can read a frame's routing without touching V8.
- **Data plane** — every JS value. One `ValueBlob` slot per crossing, produced
  by V8's own serializer on the writing side and read by V8's own
  deserializer on the other. No hand-written value codec sits between the two
  V8s.

The direction a frame travels is known from context, so message type bytes are
scoped per direction. A `0x01` frame from TS means `Authenticate`; a `0x01`
frame from Rust means `BridgeCall`.

---

## 1. Frame envelope

Every message, in both directions, uses the same outer envelope:

```txt
┌─────────────────────┬──────────────────┬─────────────────────────┐
│  length  (4 bytes)  │  type  (1 byte)  │  payload  (N bytes)     │
│  uint32 big-endian  │  see tables      │  message-specific       │
└─────────────────────┴──────────────────┴─────────────────────────┘
```

| Field     |               Size | Encoding         | Meaning                                                                  |
| --------- | -----------------: | ---------------- | ------------------------------------------------------------------------ |
| `length`  |            4 bytes | `u32` big-endian | Byte count of `type + payload`; an empty payload frame has `length = 1`. |
| `type`    |             1 byte | `u8`             | Message type from the direction-specific table.                          |
| `payload` | `length - 1` bytes | message-specific | Encoded as described in §3–§6.                                           |

Frame readers MUST reject:

| Condition                                      | Error            |
| ---------------------------------------------- | ---------------- |
| `length == 0`                                  | invalid frame    |
| `length > maxFrameLength`                      | invalid frame    |
| EOF inside a frame (prefix or body)            | connection error |
| unknown message type for the current direction | protocol error   |

EOF before the first byte of a frame is not a framing error, but a host
that closes in order sends `Close` first (§6).

`maxFrameLength` is 64 MiB, and 4 KiB for `Authenticate`. A sender keeps the
frames of most run messages to 65536 bytes and splits a longer message into
`Piece` frames (§5.14); a reader still accepts a longer whole frame. While
messages in pieces are under way, the runtime accepts only as long a frame as
the 64 MiB sum of §5.14 leaves room for.

The wire is versioned by the npm package version (§8). There is no
compatibility handling: both sides must carry exactly the same version, and
the handshake hard-fails otherwise.

---

## 2. Message tables

### 2.1 TS → Rust

|   Byte | Name             | Payload                 | Response                                                                                                                                                          |
| -----: | ---------------- | ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `0x01` | `Authenticate`   | `AuthenticatePayload`   | exactly one `Hello`; on a malformed payload Rust closes the socket without replying                                                                               |
| `0x02` | `Run`            | `RunPayload`            | at most one `Started`, zero or more `BridgeCall`, then exactly one `Result`; with pending background work: more `BridgeCall`s, then one `RunComplete`             |
| `0x03` | `Precompile`     | `PrecompilePayload`     | exactly one `PrecompileResult`                                                                                                                                    |
| `0x04` | `PrefixRun`      | `PrefixRunPayload`      | same as `Run`                                                                                                                                                     |
| `0x05` | `DisposePrefix`  | `DisposePrefixPayload`  | exactly one `DisposePrefixResult`, once the hold is dropped; idempotent (an id the member does not hold is answered too)                                          |
| `0x06` | `BridgeResponse` | `BridgeResponsePayload` | resumes the waiting sandbox bridge call                                                                                                                           |
| `0x07` | `Terminate`      | `TerminatePayload`      | `u32 runId, u8 mode` — `0` soft: abandon at the run's next turn boundary; `1` hard: interrupt executing JS now. Rust answers one `Result` with `ERR_ABORTED` (§6) |
| `0x08` | `Stats`          | empty                   | exactly one `StatsResult`                                                                                                                                         |
| `0x09` | `StreamChunk`    | `StreamChunkPayload`    | one chunk of a streamed body (§5.5), inside the granted credit window; no reply                                                                                   |
| `0x0A` | `StreamEnd`      | `StreamEndPayload`      | end of a streamed body: clean EOF or a source failure; no reply                                                                                                   |
| `0x0B` | `StreamPull`     | `StreamPullPayload`     | credit grant for an outbound streamed body (§5.5); no reply                                                                                                       |
| `0x0C` | `StreamCancel`   | `StreamCancelPayload`   | the host cancelled an outbound streamed body (§5.5); no reply                                                                                                     |
| `0x0D` | `Close`          | empty                   | orderly close: the host is done with the connection; no reply, Rust ends the session (§6)                                                                         |
| `0x0E` | `ListPrefixes`   | `ListPrefixesPayload`   | exactly one `ListPrefixesResult`; supervisor role only, a `node` peer gets a refusal and the connection stays (§5.10)                                             |
| `0x0F` | `Drain`          | `DrainPayload`          | one `DrainResult`, none if the connection ends first; a `node` peer gets `refused` and the connection stays (§5.12)                                               |
| `0x10` | `Revoke`         | `RevokePayload`         | no reply; supervisor role only, ignored from a `node` peer (§5.12)                                                                                                |
| `0x11` | `Grant`          | `GrantPayload`          | no reply; supervisor role only, ignored from a `node` peer (§5.15)                                                                                                |
| `0x12` | `Piece`          | `PiecePayload`          | one piece of a large run message, or the end of one that is dropped (§5.14); no reply.                                                                            |
| `0x13` | `Shed`           | `ShedPayload`           | no reply; supervisor role only, ignored from a `node` peer (§5.16)                                                                                                |

### 2.2 Rust → TS

|   Byte | Name                  | Payload                      | Notes                                                                                                            |
| -----: | --------------------- | ---------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `0x01` | `BridgeCall`          | `BridgeCallPayload`          | Sandbox called a configured host global/function or host import.                                                 |
| `0x02` | `Result`              | `RunCompletionPayload`       | Final completion for `Run` or `PrefixRun`; sent exactly once. Includes captured stdout/stderr arrays.            |
| `0x03` | `PrecompileResult`    | `PrecompileResultPayload`    | Result of `Precompile`.                                                                                          |
| `0x04` | `Log`                 | `DiagnosticLogPayload`       | Internal runtime diagnostic; not sandbox stdout/stderr.                                                          |
| `0x05` | `Hello`               | `HelloPayload`               | Handshake acknowledgement; the first frame the runtime sends, answering `Authenticate`.                          |
| `0x06` | `StatsResult`         | `StatsPayload`               | Capacity/usage snapshot answering a `Stats` request.                                                             |
| `0x07` | `RunComplete`         | `RunCompletePayload`         | Final frame of a run whose `Result` reported pending background work; frees the run's slot.                      |
| `0x08` | `StreamPull`          | `StreamPullPayload`          | Credit grant: the sandbox consumed streamed-body bytes; the host may send that many more (§5.5).                 |
| `0x09` | `StreamCancel`        | `StreamCancelPayload`        | The sandbox cancelled a streamed body; the host stops pumping and releases the source (§5.5).                    |
| `0x0A` | `StreamChunk`         | `StreamChunkPayload`         | One chunk of an OUTBOUND (sandbox → host) streamed body, inside the host-granted credit window (§5.5).           |
| `0x0B` | `StreamEnd`           | `StreamEndPayload`           | End of an outbound streamed body: clean EOF, or a guest source failure the consumer's read rejects with (§5.5).  |
| `0x0C` | `DisposePrefixResult` | `DisposePrefixResultPayload` | Answer to `DisposePrefix`, sent after the prefix is dropped (§5.3).                                              |
| `0x0D` | `ListPrefixesResult`  | `ListPrefixesResultPayload`  | Answer to `ListPrefixes`: the prefixes the runtime holds, or a refusal (§5.10).                                  |
| `0x0E` | `StatsPush`           | `StatsPushPayload`           | Unrequested, supervisor peers only: load and the running turns, right after `Hello` and then every tick (§5.11). |
| `0x0F` | `DrainResult`         | `DrainResultPayload`         | Answer to `Drain`: drained, busy, or refused (§5.12).                                                            |
| `0x10` | `Started`             | `u32 runId`                  | The next thing the runtime does for the run is execute sandbox code (§5.13).                                     |
| `0x11` | `Piece`               | `PiecePayload`               | One piece of a large run message (§5.14).                                                                        |
| `0x12` | `SlotLimit`           | `SlotLimitPayload`           | Unrequested, `node` peers only: how many runs this member may have in flight (§5.17).                            |

---

## 3. Primitive payload encodings

All integers are big-endian.

| Type          | Encoding                              |
| ------------- | ------------------------------------- |
| `u8`          | 1 byte                                |
| `u16`         | 2 bytes, big-endian                   |
| `u32`         | 4 bytes, big-endian                   |
| `u64`         | 8 bytes, big-endian                   |
| `f64`         | 8 bytes, IEEE-754 big-endian          |
| `bool`        | `u8`: `0 = false`, `1 = true`         |
| `String`      | `u32 byteLength` + UTF-8 bytes        |
| `Bytes`       | `u32 byteLength` + raw bytes          |
| `Optional<T>` | `u8 present`; if `1`, followed by `T` |
| `List<T>`     | `u32 length` + repeated `T`           |
| `ValueBlob`   | `u32 byteLength` + V8 blob (§4)       |

Strings MUST be valid UTF-8. Decoders MUST reject invalid booleans and invalid
optional presence bytes.

A `List<T>` length MUST be backed by the payload that carries it. Every entry
costs at least one byte on the wire, so a length greater than the number of
bytes remaining describes a payload that cannot exist and MUST be rejected as
malformed before a decoder sizes anything from it. A decoder that does size a
collection from a wire-supplied length MUST also be able to decline: a
reservation it cannot satisfy is a decode error for that connection, never a
process-level failure.

---

## 4. Value encoding

Every JavaScript value that crosses the boundary — exports, data globals,
host-module data leaves, bridge arguments, bridge return values, error
`fields` — is a **V8 serialization blob**: the byte format produced by V8's
`ValueSerializer` and consumed by V8's `ValueDeserializer`.

The slot is always the same shape, in both directions:

```txt
┌──────────────────────┬────────────────────────────┐
│  byteLength (u32 BE) │  V8 serialization blob     │
└──────────────────────┴────────────────────────────┘
```

There is **no tag byte**: there is exactly one value codec, so nothing needs
discriminating. Where a slot is optional it keeps the usual `Optional<T>`
presence byte in front (`u8 present`, then the slot).

| Direction | Slot                      | Frame                          | Blob Content                                                     |
| --------- | ------------------------- | ------------------------------ | ---------------------------------------------------------------- |
| TS → Rust | data-global value         | `Run`/`Precompile`/`PrefixRun` | the value                                                        |
| TS → Rust | host-module data leaf     | `Run`/`Precompile`             | the value                                                        |
| TS → Rust | bridge resolve value      | `BridgeResponse` (ok = 1)      | the value                                                        |
| TS → Rust | bridge error `fields`     | `BridgeResponse` (ok = 0)      | the fields object                                                |
| Rust → TS | bridge call `args`        | `BridgeCall`                   | **one blob = the whole args array**                              |
| Rust → TS | module exports            | `Result` (ok = 1)              | **one blob = one `{name: value}`**                               |
| Rust → TS | run error `fields`        | `Result` (ok = 0)              | the fields object                                                |
| Rust → TS | precompile error `fields` | `PrecompileResult`             | the fields object (reserved: `ERR_PREFIX_ID_TAKEN` carries none) |

One blob per crossing, never one blob per value: serializing N values together
is measurably faster than N blobs, produces the same total bytes, and
preserves identity between values that reference the same object.

### 4.1 Implementation requirements

Both sides must set these up exactly; each detail is load-bearing.

**TypeScript host** (`src/v8-codec.ts`):

- Out: `new v8.DefaultSerializer()`, then
  `_setTreatArrayBufferViewsAsHostObjects(false)` — **mandatory**. Node's
  default `v8.serialize()` writes typed arrays with a Node-private
  host-object tag that a plain (non-Node) V8 rejects at read time. Then
  `writeHeader()`, `writeValue()`, `releaseBuffer()`.
- In: `v8.deserialize()` (handles byteOffset views correctly).

**Rust runtime** (`src/blob.rs`):

- Out: `v8::ValueSerializer` with `write_header()` **before** `write_value()`.
- In: `v8::ValueDeserializer` with `read_header()` **before** `read_value()`.
  Skipping `read_header` does not fail cleanly — the format-version byte is
  then read as a value tag and every payload dies with a misleading
  host-object error.
- Neither delegate claims host objects, so the bytes stay plain-V8 readable.

### 4.2 What crosses

The boundary carries **data, not behavior**. What V8's format can represent,
arrives as a real instance:

| Value                                             | Result                                        |
| ------------------------------------------------- | --------------------------------------------- |
| `undefined`, `null`, boolean, number, string      | as-is                                         |
| `bigint`                                          | as-is, arbitrary precision                    |
| `Date`, `Map`, `Set`, `RegExp`                    | real instance                                 |
| `Error` (and subclasses)                          | real instance; `message` and `name` survive   |
| `ArrayBuffer`, every `TypedArray`, `DataView`     | real instance, element type preserved         |
| a `subarray` window                               | only the window's bytes                       |
| plain objects and arrays, including sparse arrays | as-is                                         |
| cyclic and shared references                      | back-references; object identity is preserved |

What cannot be represented is rejected **loudly**, in both directions:

| Value                                       | Error                                                                                        |
| ------------------------------------------- | -------------------------------------------------------------------------------------------- |
| function                                    | `ERR_EXPORT_NOT_SERIALIZABLE` or `ERR_FUNCTION_ARGUMENT_NOT_SUPPORTED` depending on boundary |
| unresolved `Promise`                        | `ERR_EXPORT_NOT_SERIALIZABLE`                                                                |
| `Symbol`                                    | `ERR_EXPORT_NOT_SERIALIZABLE`                                                                |
| `WeakMap` / `WeakSet` / `Proxy`             | `ERR_EXPORT_NOT_SERIALIZABLE`                                                                |
| any of the above returned by a host handler | `ERR_HOST_BRIDGE`                                                                            |

A run whose exports contain a function or an unresolved promise reports the
offending export by name (`export "handler" is a function`); anything V8
refuses deeper in the graph reports V8's own data-clone message.

**Class instances flatten silently.** `new Tenant()` arrives as
`{ id: "t1" }` — its own enumerable properties, no prototype, no methods.
This is an accepted trade-off, not an oversight: Node's serializer exposes no
hook to reject class instances (workerd's `treatClassInstancesAsPlainObjects
= false` is a V8 patch that is not available here). Copy what you mean to
send into a plain object. Custom classes that must survive intact need a
per-type serializer, which is roadmap work, not a flag.

**`"__proto__"` as an own key passes through as a plain own key.** V8's
serializer writes it as an own data property and the deserializer _defines_
it (never `[[Set]]`s it), so the receiving object's prototype is untouched
and no prototype pollution is possible:

```js
// host handler returns:
Object.defineProperty({ x: 1 }, '__proto__', { value: { polluted: true }, enumerable: true })
// sandbox receives an object where:
//   Object.hasOwn(v, '__proto__') === true
//   Object.getPrototypeOf(v)      === Object.prototype
//   ({}).polluted                 === undefined
```

Objects are serialized with their own enumerable string-keyed properties;
prototype methods and non-enumerable properties are not carried.

### 4.3 Example

Sandbox code:

```js
export default { ok: true }
export const count = 2
```

The `exports` slot is **one** blob holding a single flat object — `default`
is not a separate field in the run result, it is just the property named
`"default"`:

```ts
const result = {
  ok: true,
  exports: {
    default: { ok: true },
    count: 2,
  },
  stdout: [],
  stderr: [],
  durationMs: 1,
}
```

Byte-level, the frame slot is `u32 byteLength` followed by the blob, whose
first two bytes are V8's header tag `0xFF` and the serialization **format
version** (the value the handshake in §5.1 agrees on).

### 4.4 Host types

Some classes cross as **real instances** rather than flattening the way §4.2
describes. They use V8's own host-object escape hatch — the same mechanism
workerd uses (`src/workerd/jsg/ser.h`).

A host object is written as V8's `kHostObject` tag (`0x5C`) where a value is
expected, followed by an embedder-defined payload: a type tag and then
whatever that type's codec writes. This section defines the framing; each
registered type defines its own body.

The set of types is **open**. Adding one means allocating a tag and
registering a codec pair on both sides; nothing else in the protocol changes.
The first family to be registered is the web types (`Headers`, `Request`,
`Response`).

#### 4.4.1 Type tags

One registry for the whole protocol. **Numeric values never change.** `0` is
reserved so that a stray zero is never a valid type.

| Tag | Type             | Status                                    |
| --- | ---------------- | ----------------------------------------- |
| 0   | _invalid_        | reserved; reading it is a protocol fault  |
| 1   | `Headers`        | implemented                               |
| 2   | `Request`        | implemented                               |
| 3   | `Response`       | implemented                               |
| 4   | `ReadableStream` | **reserved, not implemented** (see 4.4.5) |
| 5   | `WritableStream` | **reserved, not implemented**             |
| 6   | `WebSocket`      | **reserved, not implemented**             |
| 7   | `AbortSignal`    | **reserved, not implemented**             |
| 8   | `DOMException`   | **reserved, not implemented**             |
| 9   | `Blob`           | **reserved, not implemented**             |
| 10  | `FormData`       | **reserved, not implemented**             |
| 11  | `URLPattern`     | **reserved, not implemented**             |

Reading a tag that this build does not implement is
`ERR_TYPE_NOT_SERIALIZABLE`, not a protocol fault: it is the expected outcome
of a peer built with a wider type set, and the message names the tag.

#### 4.4.2 Payload primitives

Inside a host-object payload the integers are V8's own **varint** encoding
(`ValueSerializer::WriteUint32` / `ReadUint32`) — _not_ the big-endian frame
integers of §3. Three composites are used:

```txt
str   := u32 byteLength, UTF-8 bytes             (no NUL terminator)
value := a nested V8 value, written with WriteValue / read with ReadValue
blob  := u32 byteLength, V8 serialization blob   (byteLength 0 = absent)
```

`value` is the important one. Anything that is already a JavaScript object on
both sides — the header list, the body — is written with a nested `WriteValue`
rather than framed by hand. V8 then walks it internally instead of the embedder
pushing elements across the API boundary one at a time, which is the cost
measured at ~87 ns per `obj.set()` when the old `WireValue`
codec. Only scalars that are _not_ already JS values (a status code, a URL
string being read out of an instance) are hand-framed.

#### 4.4.3 Headers

Used by `Request` and `Response`, and as the whole payload of tag 1.

```txt
value   entries   // one flat array: [name, value, name, value, …]
```

Names are pre-lowercased. The array is flat rather than an array of pairs
because that is how the sandbox stores headers internally, so neither side has
to rebuild it.

No name is special-cased. An earlier draft interned ~40 common names to a
single varint the way workerd does (`api/headers.c++`), which saves roughly
100 bytes per response — but it requires a frozen lookup table duplicated in
both codecs, and a table that drifts by one position delivers headers under
the **wrong names** silently. Not worth that failure mode at this scale.

Duplicates are separate entries, so multiple `set-cookie` values survive
intact — a `Record<string, string>` cannot represent them and must not be used
as an intermediate anywhere on either side.

Readers **must** reject an array longer than 2048 elements (1024 entries), and
an odd-length array, before constructing anything.

#### 4.4.4 Request and Response

```txt
request (tag 2)
  str     url
  str     method       // uppercased; "GET" is written explicitly
  value   headers      // §4.4.3
  value   body         // null | string | Uint8Array
  blob    extras       // plain data only — see below

response (tag 3)
  u32     status
  str     statusText   // "" when unset
  value   headers
  value   body
  blob    extras
```

There is no body-kind discriminator: V8 records whether the value is `null`, a
string, or a typed array, so the reader gets the right type back without the
two sides agreeing on a tag byte. Writing the body as a nested value also means
V8 copies the bytes once, straight out of the backing store; hand-framing it
required a copy into an intermediate buffer and then a second copy into the
serializer.

A body that is anything else — a stream — is validated before it reaches V8,
so a refusal names the real problem rather than surfacing as "could not be
cloned". Sandbox → host, a stream body (a hydrated inbound stream passed
through, or an async iterable wrapped at `Request`/`Response` construction)
is legal exactly on the RESULT leg of a session run: the inline body slot is
written as `null` and the outbound stream id rides in `extras` as
`bodyStream`; on every other leg (exports, bridge arguments, hold-mode runs)
it is refused with a message naming the remedy. Host → sandbox, a large body
crosses as a **stream handle** in the descriptor (§4.4.6) with the bytes
following as `StreamChunk` frames — see §5.5.

`extras` is a length-delimited V8 blob holding a plain object of
forward-compatible fields. It exists so new fields can be added **without
allocating a new type tag** — the pattern workerd uses for the same reason
(`Request::serialize` in `api/http.c++`). A zero byteLength means no extras.
One field is defined today: `bodyStream` (a `u32` outbound stream id) on the
sandbox → host result leg, when the body streams (§5.5).

`extras` must contain only plain data. It must **not** contain a nested host
object: the host side hand-writes these payloads (§4.4.6) and Node cannot emit
a host object inside a `writeValue` graph.

#### 4.4.5 What does not cross

Every case below reports `ERR_TYPE_NOT_SERIALIZABLE` with a message naming
the type and the reason. There is one code for all of them, deliberately:
the type set is open, and a caller's handling of "this value cannot cross"
does not differ per type.

| Value                                                           | Reason                        |
| --------------------------------------------------------------- | ----------------------------- |
| a sandbox stream body anywhere but a session run's result       | not self-contained            |
| `WebSocket`, `AbortSignal`                                      | not self-contained            |
| a tag this build does not implement                             | unimplemented type            |
| a host type nested below the top level of a host → sandbox slot | unreachable position (§4.4.6) |
| a host value deeper than V8's deserializer stack                | too deep (§4.4.6)             |

Types that are **not self-contained** are the general category, borrowed from
workerd's `ExternalHandler` split (`jsg/ser.h:62`): a value that refers to a
resource elsewhere rather than carrying its content. Such a value can only be
serialized in a context that offers somewhere to put the reference. iso4 has
no such context today, so the answer is always the error; the seam exists so
one can be added without touching any tag.

Streams are the clearest instance. workerd can serialize a `ReadableStream`
because its boundary sits on a live capability-passing RPC connection:
`ReadableStream::serialize` writes no bytes at all, it mints a
`capnp::ByteStream` capability and pumps the body over that connection
afterwards. iso4 has the equivalent channel exactly on the per-run legs —
the run-tagged stream frames of §5.5 — which is why a body may stream there
(inbound: call args and bridge responses; outbound: the run's result) and
nowhere else. Tags 4–6 stay reserved so a first-class stream type later is
not a format change.

#### 4.4.6 Direction asymmetry

The two directions use different mechanisms. Both support nesting at any depth;
they get there differently.

| Leg                          | Mechanism                                     |
| ---------------------------- | --------------------------------------------- |
| Rust writes (sandbox → host) | V8 routes automatically on internal fields    |
| Node reads (sandbox → host)  | `v8.Deserializer` subclass, `_readHostObject` |
| Node writes (host → sandbox) | **branded plain objects** — see below         |
| Rust reads (host → sandbox)  | ordinary deserialize, then a rehydration walk |

The sandbox classes are backed by `FunctionTemplate` instances with internal
fields, so V8 routes them to `WriteHostObject` off a map field read, with
`HasCustomHostObject()` left `false`. No embedder callback fires for ordinary
objects. Enabling it would make V8 call back into the embedder for _every_ plain
object serialized.

The internal field is deliberately left **empty** (zeroed at construction).
The type tag lives in a **private-symbol property** stamped onto every
instance at construction. Private symbols are unreachable from guest JS, so
the tag cannot be forged or removed, and identifying an instance never
consults guest-mutable state (`globalThis` lookups, `instanceof`,
`Symbol.hasInstance`). The runtime likewise captures the three class
references once at install time into private slots, so rehydrating an
instance wires its prototype from a stable handle rather than the live
global.

Node has no write-side equivalent. `v8.Serializer` exposes no delegate to
JavaScript and `_writeHostObject` never fires for a class instance — the object
silently flattens. So the host does not attempt it: each instance is replaced
by a plain object carrying the same fields plus a **brand key** holding its
type tag, the graph is serialized normally, and the runtime walks the result
substituting real instances.

The brand key is `__iso4_ht_` followed by the backend's 16-byte descriptor
token (§5.1) in lowercase hex — 42 characters total. The runtime rehydrates a
descriptor **only** under that exact key: because the key contains the
session's random token, inbound structured data cannot name it, so a
descriptor-shaped object in untrusted data (including one carrying the
well-known `__iso4_ht_` prefix) passes through as the plain data it is. No
property name is reserved.

```txt
// brand key:        __iso4_ht_<32 hex chars of the session token>
// host has:         { meta: 'x', res: Response }
// host serializes:  { meta: 'x', res: { [brandKey]: 3, status: 200,
//                                       statusText: '', headers: [...],
//                                       body: Uint8Array } }
```

A descriptor whose body outgrew the host's probe carries a `bodyStream`
field (a `u32` stream id) instead of inline body bytes; the runtime hydrates
it into a socket-backed stream the sandbox reads through `.body` and the body
helpers, with the bytes following as `StreamChunk` frames (§5.5). Only
stamped descriptors are interpreted at all, so untrusted data cannot name a
stream handle.

Because the graph is an ordinary V8 value, nesting, cycles, `Map`/`Set` and
object identity all work for free, and a new type costs one tag plus one
constructor in the rehydration switch. The walk runs only on host → sandbox
legs — bridge responses, data globals, and call args — and is guarded by a
byte scan for the session brand key, so a payload with no stamped descriptors
pays only that scan (the random token in the needle makes false positives
practically impossible). Neither side caps nesting depth: the host walk
suspends on an `await` at every level and the runtime walk is iterative over
an explicit worklist with a visited map, so a cycle ends and a shared
descriptor keeps one identity. The practical ceiling is V8's own stack check
in its serializer and deserializer, in the low thousands of levels. The
writing side surfaces V8's `RangeError` as an encode failure (a thrown error
from `run()`/`call()`, `ERR_HOST_BRIDGE` from a handler); the reading side
fails the run with `ERR_TYPE_NOT_SERIALIZABLE` on every leg.

The asymmetry is safe because the two directions never share a reader: Rust reads
what Node writes and vice versa, never both.

Sandbox-side subclasses (`class My extends Response {}`) keep their internal
fields, receive the type stamp in the shell constructor `super()` reaches, and
route normally. A _lookalike_ that re-points its prototype without calling the
real constructor has no internal field and no stamp: it crosses as the plain
data it is.

#### 4.4.7 Versioning

Following workerd's rule (`jsg/ser.h`): the byte sequence for a given tag is
frozen once anything has written it. A changed layout means a **new tag**,
with the reader for it deployed everywhere before any writer starts emitting
it. Additive fields go in `extras` and need no tag at all.

---

## 5. Message payload schemas

### 5.1 Handshake

`AuthenticatePayload` (TS → Rust, MUST be the first frame on every connection):

| Field             | Encoding                 | Notes                                                                                          |
| ----------------- | ------------------------ | ---------------------------------------------------------------------------------------------- |
| `version`         | `String`                 | The host's npm package version; must equal the runtime's.                                      |
| `role`            | `u8`                     | `0 = node`, `1 = supervisor` — see below.                                                      |
| `incarnation`     | `Optional<u64>`          | Read for the supervisor fence; ignored with role `node`. Node always sends absent — see below. |
| `probe`           | `u32 byteLength` + bytes | A serialized `null` — see below.                                                               |
| `descriptorToken` | `u32 byteLength` + bytes | Exactly **16 random bytes** — see below (§4.4.6).                                              |
| `member`          | `Optional<16 bytes>`     | The member number. Present with role `node`, absent with role `supervisor` — see below.        |
| `pinned`          | `u8`                     | Only behind a member number: 1 when `maxConcurrentRuns` is set, else 0 — see below.            |

**The version is the frozen front.** It never moves; new fields go behind
it. The runtime reads it alone first, so a peer of another version gets a
`Hello` with status `1` even when the rest of its payload has another layout.
The runtime's `Hello` starts with `status` and then its own `version`, also
frozen. Both sides carry the npm version of `@iso4/sandbox`:
`scripts/build-native.ts` hands it to cargo as `ISO4_VERSION`, and a binary
built without it carries `0.0.0-dev`.

The payload ends with `pinned`, or with the absent member number; a wrong-size
token, a `role` other than 0 or 1, a member number missing from a `node` or
sent by a `supervisor`, a `pinned` other than 0 or 1, and trailing bytes are
rejected as malformed. There is no auth token — access to the socket is controlled by the owner-only (0700)
pool directory it lies in (§9), which the kernel checks on every
`connect(2)`.

**The role.** The runtime believes the role as sent; the socket directory
stays the only access control. Node always sends `0`. A `supervisor` peer
skips only the V8 probe comparison below: its `probe` is still parsed and may
hold any bytes, and the version check and everything else apply as
for `node`. The runtime's `Hello` to a supervisor still carries its own probe.

**The incarnation fence.** The runtime remembers the highest `incarnation` it
accepted from a supervisor. A supervisor with a lower one gets a `Hello` with
status `3` and the connection closes. An equal or higher one is accepted;
a higher one also closes every open supervisor connection that authenticated
with a lower one. A supervisor without an `incarnation` takes no part in the
fence. `node` connections are never fenced.

**The descriptor token** is not an authentication secret; it authenticates
**data**, not peers. It is the `secret` of the `Welcome` (§9): 16 random bytes,
the same for every connection of every sandbox object that shares the process, so
that a warm instance that one of them caused reads what another one sends. Host-emitted host-type descriptors
(§4.4.6) are stamped with the brand key derived from it, and the runtime
rehydrates only descriptors carrying that key — so inbound structured data
that merely looks like a descriptor is never reinterpreted as a host type.
The token never reaches sandbox code: descriptors are replaced wholesale, key
and all, before a value is handed to guest JS.

**The member number** says which sandbox object a connection belongs to. The
host draws 16 random bytes once per sandbox and sends the same number on every
connection, the one for `stats()` included. The runtime holds prefixes per
member (§5.3): `Precompile`, `PrefixRun` and `DisposePrefix` mean the prefixes
of the member whose connection they come on. When the last open connection of a
member ends, however it ends, the runtime drops all its holds, as by
`DisposePrefix`; as long as one is open they stay. A connection that is
accepted while the last one ends either keeps the holds or finds them gone, and
nothing prepared on it is lost. Waiting runs take turns member by member, and
while a member has an open connection, some of the places for them are kept for
it (`ERR_CAPACITY_CPU`, §7). The number is believed as sent, like the role.
A `supervisor` is no member; prefixes it prepares are held for its connection
alone.

**`pinned`** says that the member goes by a number of its own. The runtime then
sends it no `SlotLimit`, and takes only what its runs take up from the others
(§5.17). It is the same on every connection of a member.

`HelloPayload` (Rust → TS, the first frame the runtime sends):

| Field     | Encoding                 | Notes                                                                                           |
| --------- | ------------------------ | ----------------------------------------------------------------------------------------------- |
| `status`  | `u8`                     | `0 = ok`, `1 = version mismatch`, `2 = V8 format mismatch`, `3 = stale incarnation`.            |
| `version` | `String`                 | The runtime's npm package version.                                                              |
| `childId` | `u64`                    | The runtime's `--id`.                                                                           |
| `kind`    | `u8`                     | The runtime's `--kind`: `0 = none` (flag absent), `1 = prefix`, `2 = oneoff`, `3 = quarantine`. |
| `key`     | `Optional<String>`       | The runtime's `--key`; absent without it.                                                       |
| `probe`   | `u32 byteLength` + bytes | The runtime's own serialized `null`.                                                            |
| `message` | `String`                 | Actionable detail for a non-zero status; empty when `status = 0`.                               |

Every `Hello` carries the three facts, rejections included. They come from
the runtime's flags: `--id <u64>` (required; the runtime exits 1 without it),
`--kind prefix|oneoff|quarantine` (optional) and `--key <s>` (optional,
§5.2). `kind` changes no behaviour yet; it is only reported. Node starts
each runtime with `--id` from a counter that begins at 1 in each instance of
the sandbox module, so in each `worker_threads` thread: ids are not yet unique
across threads. Node decodes the facts without using them yet. The host
rejects trailing bytes after `message`.

**The `Authenticate` frame is read on its own terms.** It arrives from a peer
that has shown nothing yet, so it does not get the frame ceiling the rest of
the connection uses (§2): the runtime caps it at **4 KiB**, which is ample for
a version string, a role byte and a short probe, and it MUST arrive complete within **2
seconds** of the connection being accepted. The deadline covers the frame as a
whole rather than each read within it, so a peer that sends its bytes slowly is
bounded by the same budget as one that sends nothing. Both are enforced only
before authentication; once the handshake is accepted, reads have no deadline,
because a pooled connection legitimately sits idle between runs. A peer that
misses either is dropped without a reply.

**Why the probe.** Values cross as V8 serialization blobs, so both V8s must
agree on the serialization **format version**. V8 bumps that version over
time and `ReadHeader` hard-rejects anything newer than the reader knows;
neither Node nor rusty_v8 exposes a way to pin what they write. The probe is
a serialized `null`: byte 0 is the header tag `0xFF` and byte 1 is the
writer's format version.

**The runtime's read and write versions are split.** The runtime's V8
natively writes format 16, which no released Node (22–26) can read — but
below 4 GB (always true under the frame ceiling, §2) the version-16 byte
stream is identical to version 15 except for the header's version byte. The
runtime therefore relabels every blob it emits to **version 15** (the same
mechanism Deno ships for `v8.serialize` interop), while accepting peer
probes up to the version it **reads** (16). So the Hello probe advertises
15, a host on Node 22–26 (writes 15) and a host on Node 27+ (writes 16)
both pass the check, and one binary spans the bump.

**The check is startup-only and hard-fails.** There is no per-frame
negotiation and no fallback codec:

1. The runtime computes its own probe once at process start, in a throwaway
   isolate. At handshake time the check is a byte comparison — no isolate
   plumbing reaches the session layer, and no per-connection V8 work happens.
2. On a version or format-version mismatch the runtime sends a
   `Hello` carrying the error status and an actionable message, then closes.
   (On a **malformed payload**, an unknown role included, it logs one line
   and closes without a `Hello` — that peer is not speaking this protocol at
   all.)
3. The host awaits the `Hello`, and empirically `v8.deserialize`s the
   runtime's probe rather than trusting the version byte alone. Any failure
   rejects `createSandbox()` with a typed error naming the remedy: update
   `@iso4/sandbox` and `@iso4/v8-*` together (§8). On status `1` the host
   reads only `status` and `version` and throws `ERR_VERSION_MISMATCH`,
   naming both versions.

Cost: one small frame each way, once per connection at `createSandbox()`
time. Never per run, never per value.

### 5.2 Run payloads

`RunPayload`:

| Field      | Encoding              | Notes                                                                                                       |
| ---------- | --------------------- | ----------------------------------------------------------------------------------------------------------- |
| `runId`    | `u32`                 | Unique on this connection; wraps unsigned at 2³². Echoed back on the `Result` and checked there — see §5.7. |
| `key`      | `Optional<String>`    | Must equal the runtime's `--key`, see Keys below. The Node host sends it absent.                            |
| `code`     | `String`              | ESM source.                                                                                                 |
| `filename` | `Optional<String>`    | Used in stack traces.                                                                                       |
| `heap`     | `HeapLimits`          | This run's heap lines (strict: no band). Only caller-set fields sent; runtime fills defaults.               |
| `limits`   | `RunLimits`           | Only caller-set fields sent; runtime fills defaults.                                                        |
| `globals`  | `List<GlobalDef>`     | Host globals + how the runtime installs each one.                                                           |
| `imports`  | `List<ImportBinding>` | Source or host import declarations.                                                                         |
| `call`     | `Optional<CallSpec>`  | Host → sandbox call resolved against the freshly evaluated module.                                          |

`PrefixRunPayload`:

| Field      | Encoding             | Notes                                                                                                                                                                                  |
| ---------- | -------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `runId`    | `u32`                | Unique on this connection; wraps unsigned at 2³². Echoed back on the `Result` and checked there — see §5.7.                                                                            |
| `prefixId` | `PrefixId`           | The id the host gave the prefix on its `Precompile`.                                                                                                                                   |
| `hash`     | 16 bytes             | The code hash sent on that `Precompile`. A prefix id the run's member does not hold with this hash fails the run with `ERR_PREFIX_UNKNOWN`.                                            |
| `limits`   | `RunLimits`          | Prefix defaults (`prepare({ limits })`) merged with the run's own, field by field; absent fields take runtime defaults. No heap block: the prefix's cap, set at `Precompile`, applies. |
| `globals`  | `List<GlobalDef>`    | Bridge stubs to re-install; subset of predeclared. Always `bridge` kind (values are replayed from the stored prefix defs).                                                             |
| `imports`  | `List<ImportRebind>` | Locations of host-import function leaves whose handler was replaced for this run.                                                                                                      |
| `call`     | `CallSpec`           | Host → sandbox call resolved against the prefix module's exports. Not optional: a prefix run always calls an export.                                                                   |

`CallSpec`:

A host → sandbox function call. `exportPath` addresses a callable **relative
to the module's exports** — a top-level exported function (`"handler"`) or a
method on an exported object (`"default.fetch"`) — never `globalThis`. The
receiver is the object the final path segment was read from (plain `a.b.c()`
semantics; the namespace itself for a single segment), and property reads
follow the prototype chain so `export default new Worker()` resolves
prototype methods. Resolution happens after the module settles, inside the
run's CPU budget (a segment may be an accessor). A path that does not resolve
— or resolves to something not callable — fails the run with
`ERR_CALL_TARGET_NOT_FOUND`. Segment count is capped at 16.

When `call` is present the run's **result value is the called function's
return value** (awaited first when it is a Promise) instead of the exports —
never both. The completion payload is unchanged: it carries exactly one value
blob either way, and the host knows which it asked for. `maxExportBytes`
applies to the value blob; a sync return value completes inside the run's
start turn, while an async one suspends on the same turn machinery as the
module promise (bridge calls included). A `PrefixRun` always carries a
call, so its value is always the call's return value.

| Field        | Encoding    | Notes                                                                                                                                               |
| ------------ | ----------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `exportPath` | `String`    | Dot-separated path relative to the module's exports.                                                                                                |
| `argsBlob`   | `ValueBlob` | **One** blob holding the whole argument array — same convention as `BridgeCall` args (§5.4); host types (`Request`, …) rehydrate to real instances. |

Call args are host-authored (the trusted direction), so no dedicated size
limit applies — like bridge responses, the frame read is capped by `memoryMb`.

`PrecompilePayload`:

| Field       | Encoding              | Notes                                                                                               |
| ----------- | --------------------- | --------------------------------------------------------------------------------------------------- |
| `requestId` | `u32`                 | Correlation id, echoed on the `PrecompileResult`; the host matches replies by id, never by order.   |
| `hash`      | 16 bytes              | The code hash, see below.                                                                           |
| `id`        | `PrefixId`            | The host-chosen prefix id, 1 to 200 bytes (§5.3).                                                   |
| `key`       | `Optional<String>`    | Must equal the runtime's `--key`, see Keys below. The Node host sends it absent.                    |
| `code`      | `String`              | ESM prefix source.                                                                                  |
| `filename`  | `Optional<String>`    | Used in stack traces.                                                                               |
| `heap`      | `HeapLimits`          | The prefix's heap lines (managed: band applies). Stored with the prefix; every run on it gets them. |
| `globals`   | `List<GlobalDef>`     | Declares the global shape; stored and replayed into every run.                                      |
| `imports`   | `List<ImportBinding>` | Stored with the prefix; host imports declare bridge shape.                                          |

The code hash is SHA-256 over two runs of this payload's bytes as encoded,
`code` + `filename`, then `globals` + `imports` (skipping `heap`); its first
16 bytes. `requestId`, `id`, `key` and the limits are not in it. The runtime recomputes
it; a mismatch is a malformed payload and closes the connection.

**Keys.** The runtime takes an optional `--key <s>` flag at start; absent, it
is keyless. Every `Run` and `Precompile` carries a `key`, which must equal the
runtime's exactly, and an absent key equals only an absent key: a keyed
runtime refuses a frame without a key, a keyless runtime one with a key.
`PrefixRun` carries no key; its prefix was checked at `Precompile`. A key
that does not match fails that request alone with `ERR_INTERNAL` (a `Run`
as a failed `Result`, a `Precompile` as a failed `PrecompileResult`, nothing
stored); the message names the key the frame carried, quoted and escaped,
and the connection stays open. A present key is any UTF-8 string of 1 to 200
bytes; a frame whose key is empty or longer is a malformed payload and closes
the connection. A `--key` value that is empty or longer than 200 bytes makes
the runtime log one line and exit 1. The key is printed on the fatal crash
line as `key="..."`. The key is a label that routes work and catches
misrouting, not a secret: every `Hello` carries it, so any peer that can open
the socket can read it.

The runtime stores **versions** of a prefix: one per `id`, `hash` and resolved
heap lines (§5.3). A `Precompile` for an id its member holds stores nothing:
with the same `hash` and the same resolved heap lines it answers `ok` (the same
prefix), otherwise it fails with `ERR_PREFIX_ID_TAKEN` and the held prefix
stays. What other members hold under the id does not matter: if one has the
same version, the member holds that one too, with its warm instances and code
cache; otherwise the runtime stores another version next to it.
A broken version is the exception: a `Precompile` with the same `hash` and heap
lines, from a holder or a new member, stores the source again as a fresh
prefix for all its holders, so its next run
cold-starts anew; other code or heap lines are taken as above. The host counts its own handles per id and
sends `DisposePrefix` when the last one is disposed. Disposing a handle
also ends that handle's own calls on the host side: one not sent yet never
sends its `PrefixRun`, and `mode: 'abort'` sends a hard `Terminate` for
each one running or still in its grace phase; no other frame is involved. The host waits for the
`DisposePrefixResult` before it sends a `Precompile` for that id; when the
connection ends before the answer, it sends the dispose once more, only
while the same process still runs, and then goes on. A `Precompile` that meets a prefix its member still holds is
answered by the held-id rules above.

`HeapLimits`, then `RunLimits`:

The limits travel as two blocks: `HeapLimits` (`memoryMb`, `hardMemoryMb`)
on `Run` and `Precompile`, `RunLimits` (the other eight) on `Run` and
`PrefixRun`. A prefix's memory lines (objects plus buffers) are set once at
`Precompile`; a `PrefixRun` cannot change them. Every field is `Optional<u32>`. The client sends only the limits the caller
explicitly set; the runtime fills any absent field from its own defaults (it
owns the default safety posture — the numbers below live in
`crates/types/src/lib.rs` as the source of truth). An **absent** field
means "apply the runtime default"; an **explicit `0`** means "no limit" and is
distinct from absent. `cpuTimeMs` and `wallTimeMs` are the exception: they
are never `0`, and a frame that carries `0` for either is a malformed payload.

| Field                | Encoding        | Default  | Notes                                                                                                                                                |
| -------------------- | --------------- | -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `memoryMb`           | `Optional<u32>` | `128`    | `HeapLimits`. The **soft line** — the retirement trigger, not a kill. Zero = no soft line (and, with `hardMemoryMb` absent, no cap at all).          |
| `hardMemoryMb`       | `Optional<u32>` | derived  | `HeapLimits`. The **hard line** — the terminating memory line, objects plus buffers. Absent = derived from `memoryMb` (see below). Zero = uncapped.  |
| `cpuTimeMs`          | `Optional<u32>` | `5000`   | Never zero: an explicit `0` is a malformed payload and closes the connection.                                                                        |
| `wallTimeMs`         | `Optional<u32>` | `30000`  | Caps the run's own logic time (the result's `wallTimeMs`): execution + async waits, each counted to its answer's arrival. Never zero.                |
| `maxExportBytes`     | `Optional<u32>` | `16 MiB` | Max byte length of the exports value blob. Zero = no limit. Violation → `ERR_EXPORT_TOO_LARGE`.                                                      |
| `maxStdoutBytes`     | `Optional<u32>` | `1 MiB`  | Max bytes captured across all stdout lines. Zero = no limit. Lines that would exceed the cap are silently dropped.                                   |
| `maxStderrBytes`     | `Optional<u32>` | `1 MiB`  | Max bytes captured across all stderr lines. Zero = no limit. Lines that would exceed the cap are silently dropped.                                   |
| `maxBridgeCallBytes` | `Optional<u32>` | `16 MiB` | Max byte length of one bridge call's serialized args. Zero = no limit (64 MiB framing cap applies). Violation → `ERR_BRIDGE_PAYLOAD_TOO_LARGE`.      |
| `maxBridgeCalls`     | `Optional<u32>` | `10`     | Maximum total bridge calls (globals + host imports combined) a single run may make. Zero = no limit. Violation → `ERR_BRIDGE_CALL_LIMIT_EXCEEDED`.   |
| `graceMs`            | `Optional<u32>` | `30000`  | Wall budget for `waitUntil` background work after the Result ships, one budget for the whole registered set. Zero disables the grace phase entirely. |

**The two heap lines (#169).** `memoryMb` and `hardMemoryMb` resolve together
in `read_heap_limits`, so nothing downstream sees a half-decided cap. What
an ABSENT `hardMemoryMb` means depends on the frame kind, because the band
exists only for isolates that get reused:

- `Run` — **strict**. A one-off gets a fresh isolate, never reused, so there
  is nothing to retire: `memoryMb` is the terminating cap and there is no
  soft line. Identical to the pre-#169 behavior.
- `Precompile` — **managed**. The prefix's instances are reused, so
  `memoryMb` is the retirement line and a band above it terminates.

| Frame        | `memoryMb` | `hardMemoryMb` | Soft  | Hard              |
| ------------ | ---------- | -------------- | ----- | ----------------- |
| `Run`        | absent     | absent         | none  | `128`             |
| `Run`        | `n`        | absent         | none  | `n`               |
| `Run`        | any        | `h`            | none  | `h`               |
| `Precompile` | absent     | absent         | `128` | `128 + band(128)` |
| `Precompile` | `n`        | absent         | `n`   | `n + band(n)`     |
| `Precompile` | `n`        | `h` (`n < h`)  | `n`   | `h`               |
| `Precompile` | `0`        | `h`            | none  | `h`               |
| `Precompile` | `n ≥ h`    | `h`            | none  | `h`               |
| either       | `0`        | absent         | none  | uncapped          |
| either       | any        | `0`            | none  | uncapped          |

`band(n)` is `iso4_types::heap_band_mb` — `round(sqrt(8 × n))` MB, the geometric
mean of the cap and 8 MB, so a small cap gets a large share of headroom and a
large cap a small one (8 → +8, 32 → +16, 128 → +32, 512 → +64). It is
monotonic, so a larger `memoryMb` never yields a smaller ceiling.

An explicit `hardMemoryMb` is always taken as given; a soft line that could
never fire first (at or above the hard line, or on a one-off) is dropped.

Both lines measure one number, objects plus buffers (`used_heap_size +
external_memory`, the `memoryBytes` figure). Crossing the **hard** line fails
the run with `ERR_MEMORY_LIMIT`, taints the instance and fails its co-residents
with `ERR_INSTANCE_RESET` — on a one-off at the cap the caller asked for, with
no band. Within one turn an isolate can go past the line (the heap limit and
the buffer budget act separately, and V8 lets an allocation in flight
finish); it is caught at the latest when the turn ends.
Crossing the **soft** line fails
nothing: a warm instance found above it at two consecutive run completions
(`policy::SOFT_LINE_STRIKES`) is marked dead in the registry — no new joins,
dropped once its in-flight runs finish. A completion below the line clears the
count, so only sustained growth retires an instance.

`GlobalDef`:

Each host global is installed **natively** by the runtime — the client never
prepends generated source to user code, so user code always starts at line 1,
and a global's name reaches the sandbox global object through the V8 API
(`object.set`), never interpolated into an identifier position. Every entry is
a `u8` kind tag, then a `String` name, then a `bool enumerable`, then a
kind-specific tail:

| Kind Byte | Kind     | Tail                              | Install                                                                                                                            |
| --------- | -------- | --------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `0x00`    | `bridge` | —                                 | Bridge stub under `name` (issues `BridgeCall` frames).                                                                             |
| `0x01`    | `string` | `String expr`                     | Runtime evaluates `(expr)` as its own script; sets `globalThis[name]`.                                                             |
| `0x02`    | `data`   | `ValueBlob value`                 | Materialised via the value codec (§4); sets `globalThis[name]`.                                                                    |
| `0x03`    | `shim`   | `String shim, String handlerName` | Installs a bridge stub under `handlerName` and a wrapper `async (...a) => shim(await globalThis[handlerName](...a))` under `name`. |

`enumerable` is the host's per-global opt-out of enumeration (`false` installs
the public name with `DONT_ENUM`, keeping it out of `for...in` /
`Object.keys` while staying reachable by name). It applies to the name a run
sees; the runtime installs the same attribute on that name's between-runs
placeholder so the enumerated surface never differs between prepare time and
run time. Runtime-internal names (`__iso4_*`, e.g. a shim's `handlerName`)
install non-enumerable regardless of the flag.

Only `bridge` and `shim` install a bridge stub (and so require the session
socket); `string`/`data` are pure in-isolate installs. On `PrefixRun` every
entry is `bridge` kind — string/data globals and shim wrappers were declared
at `Precompile` time and are replayed from the stored prefix defs when the
prefix evaluates, so only their bridge stubs are re-installed per run.

`ImportBinding` (`Run` / `Precompile`):

Both public import flavors cross the wire structurally — the client never
generates sandbox source. A source module carries ESM text verbatim; a host
module carries its **shape** as a tree of data. The runtime builds host
modules natively (see DESIGN.md §4.3): data leaves are materialised from their
value blob, function leaves become async trampolines produced by a fixed
factory with a runtime-assigned handle ID passed as a number, and the values
reach the module through V8's `import.meta` callback — no value is ever
printed into source text.

| Field       | Encoding                              | Notes                                                                                                                                                     |
| ----------- | ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `specifier` | `String`                              | Import specifier.                                                                                                                                         |
| `kind`      | `u8`                                  | `0 = source`, `1 = host`.                                                                                                                                 |
| `source`    | `String`                              | kind 0 only. ESM source text, compiled fresh per isolate; transitive `import`s recurse back into the resolver.                                            |
| `exports`   | `List<(String name, HostModuleNode)>` | kind 1 only. Ordered top-level exports. Names must be valid JS identifiers (or `default`); the runtime re-validates before emitting them as export names. |

`HostModuleNode`:

| Tag Byte | Kind       | Tail                                 | Meaning                                                                                           |
| -------- | ---------- | ------------------------------------ | ------------------------------------------------------------------------------------------------- |
| `0x00`   | `function` | —                                    | Host function leaf; the runtime assigns handle IDs in tree-walk order over all declared bindings. |
| `0x01`   | `data`     | `ValueBlob value`                    | Constant materialised via the value codec (§4).                                                   |
| `0x02`   | `object`   | `List<(String key, HostModuleNode)>` | Nested plain object; may mix functions and data. Keys are plain property keys.                    |

Handle IDs never cross the wire: the runtime derives them from the declared
shape (depth-first over each binding, bindings in wire order) and resolves
them back to `(specifier, path)` before a `BridgeCall` frame is written.

A leaf's **path** is the list of keys from its top-level export down to the
leaf, one `String` per key. Nested keys may contain any characters, dots
included, so `{ api: { 'a.b': f } }` has the path `["api", "a.b"]` and
`{ api: { a: { b: f } } }` the path `["api", "a", "b"]` — two different
leaves. Every frame that names a leaf carries the segments, never a joined
string.

Shape depth is bounded at **64** levels, counted as a node's path length from
its top-level export (`search` is 1, `users.create` is 2). The runtime refuses
a deeper shape at decode, at the first node past the bound, as a decode error
for that connection like any other malformed payload (§3). The bound covers only the
shape: the value inside a `data` leaf is bounded only by V8's deserializer
(§4.4.5).

`ImportRebind` (`PrefixRun` only):

The declared module shapes are frozen at declaration and stored with the
prefix; a `PrefixRun` sends only the **locations** of host function leaves
whose TS handler was replaced for this run. The runtime validates each
location against the declared shape and fails the run for anything that is
not a declared host-module function leaf: `ERR_UNDECLARED_BINDING` for an
undeclared specifier or path (the same enforcement point that guards
undeclared globals), `ERR_FROZEN_BINDING` for a declared location that is
frozen with the prefix (data leaf, source module). Paths match whole key
segments. Error messages print a path dot-joined for reading, and an
undeclared path is printed up to the first key that is not declared.

The globals of a `PrefixRun` may only be bridge defs for declared bridge
stubs (plain bridge names and shim handler names). Any other def fails the
run: `ERR_FROZEN_BINDING` when its name is a declared data or string global,
`ERR_UNDECLARED_BINDING` otherwise. Globals are checked first, then import
rebinds.

| Field       | Encoding       | Notes                                                          |
| ----------- | -------------- | -------------------------------------------------------------- |
| `specifier` | `String`       | Declared host-module specifier.                                |
| `path`      | `List<String>` | Function-leaf key segments (e.g. `["someObj", "someMethod"]`). |

### 5.3 Prefix identifiers

`PrefixId`:

| Field | Encoding |
| ----- | -------- |
| `id`  | `String` |

The host chooses the id (`prepare({ id })`); the runtime generates none. Any
UTF-8 string of 1 to 200 bytes; a `Precompile` whose id is empty or longer is
a malformed payload and closes the connection. The runtime never changes an
id; its log lines print ids escaped and quoted, and the fatal crash line names
the prefix by a numeric alias instead.

An id can stand for several **versions** in the runtime, which differ in `hash`
or heap lines. Each member (§5.1) holds at most one version per id, and any
number of members can hold the same one. Versions share no instances. A
version goes with its last hold.

`DisposePrefixPayload`:

| Field       | Encoding   | Notes                                                |
| ----------- | ---------- | ---------------------------------------------------- |
| `requestId` | `u32`      | Correlation id, echoed on the `DisposePrefixResult`. |
| `prefixId`  | `PrefixId` | The prefix to give up.                               |

From a `node` peer it drops the hold of its member; with the last hold the
version goes, with its idle instances (§6). From a `supervisor` it drops every
version of the id, for all holders. The runtime answers with one
`DisposePrefixResult` after that, also when nothing was held. Busy instances
finish their runs and are dropped then.

`DisposePrefixResultPayload` is the `u32 requestId` alone for a `node` peer.
A `supervisor` peer gets what is still finishing after it:

| Field       | Encoding | Notes                                                                                |
| ----------- | -------- | ------------------------------------------------------------------------------------ |
| `requestId` | `u32`    | Echo of the request's correlation id.                                                |
| `status`    | `u8`     | `0 = disposed`: no warm instance of it is left; `1 = busy`: some are finishing runs. |
| `instances` | `u32`    | Present only when `busy`: the id's warm instances still serving runs.                |
| `running`   | `u32`    | Present only when `busy`: the runs in flight on them.                                |

A call served on an unpooled instance (the warm budget was shedding) and a
call admitted at the same moment are not counted; both finish on the old
code.

### 5.4 Bridge payloads

`BridgeCallPayload`:

| Field        | Encoding           | Notes                                                                                   |
| ------------ | ------------------ | --------------------------------------------------------------------------------------- |
| `runId`      | `u32`              | The owning run — handlers are per run, and call ids alone cannot name it.               |
| `callId`     | `u32`              | Unique within one connection (the counter spans runs).                                  |
| `targetKind` | `u8`               | `0 = global`, `1 = import`.                                                             |
| `specifier`  | `Optional<String>` | Present exactly when `targetKind = import`: the import specifier.                       |
| `exportName` | `String`           | `targetKind = global` only. The global/stub name.                                       |
| `path`       | `List<String>`     | `targetKind = import` only, in place of `exportName`. The function leaf's key segments. |
| `args`       | `ValueBlob`        | **One** blob holding the whole argument array (§4).                                     |

Host-module function leaves dispatch through the reserved `__iso4_call`
bridge stub (installed by the runtime, never declared by the client) with
their handle ID as the first argument. The runtime resolves the ID against
its handle table before writing the frame: the payload carries
`targetKind = import` plus the resolved `specifier` and leaf path, with the
ID argument stripped — handle IDs never leave the runtime. A direct sandbox
call to `__iso4_call` with an invalid handle is refused without any I/O: the
call's promise rejects with a catchable host-bridge-style error and the
attempt is recorded as `blocked`.

`BridgeResponsePayload`:

| Field    | Encoding                    | Notes                                                                                                                                                                    |
| -------- | --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `runId`  | `u32`                       | Echoed from the `BridgeCall` being answered — the session demux routes the response by it, statelessly. A response for a finished run fails the lookup and is discarded. |
| `callId` | `u32`                       | Must match the pending `BridgeCall`.                                                                                                                                     |
| `ok`     | `bool`                      | Whether the host handler succeeded.                                                                                                                                      |
| `value`  | `Optional<ValueBlob>`       | Present when `ok = true`; absent → `undefined`.                                                                                                                          |
| `error`  | `Optional<RunErrorPayload>` | Present when `ok = false`.                                                                                                                                               |

The `error` field is the bridge-error **subset** of `RunErrorPayload`:
`code` (always `ERR_HOST_BRIDGE`), `name`, `message`, the `stack` slot
(always absent — the host stack never crosses into the sandbox because it
can expose host file paths and infrastructure details), and `fields`. It
ends at `fields`: the trailing `reset` slot exists only on run-completion
errors (§5.6), never on bridge responses. `name`, `message`, and `fields` (all own-enumerable
properties of the thrown error beyond the reserved `name`/`message`/`stack`)
are carried — whatever a handler attaches to an error is the host's
responsibility, same as a returned value. Thrown primitives normalise to
`name = "Error"`, `message = String(value)`, no fields.

**Host handler errors are catchable.** Rust rejects the pending bridge Promise
with a real `Error` object rebuilt from the payload: built-in names like
`TypeError` use the matching intrinsic constructor (so `instanceof` works),
and every entry in `fields` is re-attached as a **direct own property** — the
caught error has the same shape the handler threw (`e.status`, `e.reason`, …).
Reserved keys (`name`/`message`/`stack`/`__proto__`) inside `fields` are
ignored so Error identity cannot be spoofed through the payload. Sandbox code
may catch it and continue running. Only if the rejection reaches the module's
top-level promise uncaught does the run fail with `ERR_HOST_BRIDGE`, with the
same fields preserved on the `RunErrorPayload`. Limit violations
(`ERR_BRIDGE_CALL_LIMIT_EXCEEDED`, `ERR_BRIDGE_PAYLOAD_TOO_LARGE`,
`ERR_FUNCTION_ARGUMENT_NOT_SUPPORTED`) remain fatal to the run even when
caught.

Within one run, several bridge calls can be in flight at once
(`Promise.all`): each `BridgeCall` returns a pending promise immediately, and
responses route back by `callId` in any order. Across runs, one connection can
carry several runs' bridge traffic simultaneously: the runtime's session demux
routes every run-tagged frame by its leading `runId`.

**`maxBridgeCallBytes` enforcement:** When non-zero, the runtime checks the
serialized args blob's byte length before the call leaves the engine. If it
exceeds the limit the run terminates with `ERR_BRIDGE_PAYLOAD_TOO_LARGE`
without performing any I/O. The header ahead of the blob is the frame's own
and is not counted. The args blob is never copied into a second buffer, which
would otherwise double the peak memory of every bridge call and place that
allocation before the check meant to bound it.

**BridgeResponse frame cap:** the sandbox cannot hold a response larger than
its own memory budget, so `memoryMb × 1 MiB` is the natural and only limit —
the soft line where there is one, else the hard line, which is the number the
caller named either way. The session demux enforces it per run when
routing the frame; a frame over its run's cap fails that run alone. One in
pieces (§5.14) is checked by its announced total, so it fails the run at its
first piece and the rest is thrown away. With no cap at
all the fallback is the global 64 MiB `DEFAULT_MAX_FRAME_LENGTH`. There is no
separate per-response configuration field — to allow responses larger than
64 MiB, increase `memoryMb`.

**`maxExportBytes` enforcement:** Rust copies the module namespace into a
plain object, serializes it once, and checks the resulting **blob** length
against `maxExportBytes`. If exceeded the run terminates with
`ERR_EXPORT_TOO_LARGE` before the `Result` frame is written. The limit is
measured on the bytes that actually cross the socket, so it costs nothing
extra; note a blob is roughly a third smaller than the codec it replaced at
dense payloads, so an existing `maxExportBytes` is now slightly more
permissive in terms of value count.

**`maxStdoutBytes` / `maxStderrBytes` enforcement:** Rust tracks running byte
totals in `LogBuffers`. Any console line whose addition would push the total
over the cap is silently dropped. The run itself continues normally.

**`maxBridgeCalls` enforcement:** When non-zero, Rust maintains a per-run
call counter shared across all bridge stubs. On each bridge call entry the
counter is incremented before any I/O. If the pre-increment value is already
at the limit, the run terminates with `ERR_BRIDGE_CALL_LIMIT_EXCEEDED` before
any frame is written to the socket. The runtime applies the default of `10`
when the caller leaves the field absent, so the limit is always active by
default; an explicit `0` disables it.

### 5.5 Streaming bodies

Bodies stream in both directions under the same credit protocol, with the
roles swapped per direction. Every stream frame carries the **run id**
alongside the stream id — stream ids are per-run, and frames route by run
id on the multiplexed connections.

**Inbound (host → sandbox).** A `Request`/`Response` body that outgrows the
host's probe (64 KiB) crosses as a stream handle (§4.4.6) instead of inline
bytes; small bodies keep the buffered path unchanged. Streaming applies to
the per-run host → sandbox legs (call args, bridge responses); data globals
stay buffered because their values replay per instance. The runtime
implicitly grants each stream an initial credit window of 262144 bytes at
hydration; the host may have at most that many unconsumed bytes in flight,
each chunk at most 65536 bytes; as the sandbox consumes, the runtime sends
`StreamPull` frames replenishing exactly the consumed count. A host
exceeding the window is a protocol fault that fails the run.

**Outbound (sandbox → host).** A session run's RESULT may carry a
`Request`/`Response` whose body is a stream: a hydrated inbound stream
passed through (`new Response(request.body)` — the proxy pattern), or an
async iterable of `Uint8Array`/string chunks. The handle rides in the
descriptor's `extras` (§4.4.4); the run enters the post-Result phase
(§5.8) and stays routed until the body ends. Roles mirror exactly: the
host implicitly grants the initial 262144-byte window (so production
starts eagerly), the runtime sends `StreamChunk` frames within it, and the
host replenishes with `StreamPull` as its consumer reads — the runtime
pulls the guest source only when it has credit, so a slow consumer stops
production at the source. Guest pulls execute under the phase's budgets. A
guest chunk that is neither `Uint8Array` nor string ends the stream with
an error; the run itself already succeeded — body failures are stream
events, not run failures. **Idle deadline:** an outbound stream with no
host read or cancel for 10 s is dropped by the runtime (`StreamEnd` naming
the timeout, guest cancel semantics below) — the consumer is in-process
JS, so nothing else would ever reclaim an abandoned stream.

| Frame          | Direction | Payload                                                                  |
| -------------- | --------- | ------------------------------------------------------------------------ |
| `StreamChunk`  | either    | `u32 runId, u32 streamId, Bytes data` (≤ 65536 bytes)                    |
| `StreamEnd`    | either    | `u32 runId, u32 streamId, bool ok, Optional<String> error` (when not ok) |
| `StreamPull`   | either    | `u32 runId, u32 streamId, u32 credit`                                    |
| `StreamCancel` | either    | `u32 runId, u32 streamId, String reason`                                 |

(Each direction has its own frame-type byte per §2's tables; payload
layouts are identical.)

Semantics, both directions: a clean `StreamEnd` resolves the receiver's
next read as EOF once its buffer drains; a failed one rejects the pending
read with a catchable error carrying the message. `StreamCancel` tells the
producer to stop and release the source; chunks already in flight are
dropped. Cancellation follows web-streams semantics on the guest: the
source's `cancel(reason)` runs as one budgeted turn — an async-generator
body gets `iterator.return()`, so `finally` blocks run (at yield
suspension points; a generator blocked mid-`await` queues the return,
exactly as in Node). Stream termination NEVER taints the instance. Stream
frames arriving for a completed run are discarded. A run aborted or swept
while it waits for a core can send its `Result` before its `StreamCancel`
or `StreamEnd` frames; the client discards those. During the post-Result
phase (§5.8) streams flow like bridge traffic.

### 5.6 Diagnostic log payloads

`DiagnosticLogPayload` is for internal runtime diagnostics only. Sandbox
`console.*` output is captured by Rust and returned at the end of the run in
`RunSuccessPayload` or `RunFailurePayload`.

`DiagnosticLogPayload`:

| Field     | Encoding                                               |
| --------- | ------------------------------------------------------ |
| `level`   | `u8`: `0 = debug`, `1 = info`, `2 = warn`, `3 = error` |
| `message` | `String`                                               |

Sandbox `console.log`, `console.debug`, and `console.info` map to stdout.
`console.warn` and `console.error` map to stderr. These five are the only
console methods the runtime wraps; the rest of V8's console surface is
callable and emits nothing (`docs/conformance.md`).

Prefix code shares that console. Output written while a warm instance
evaluates its prefix is carried on the completion of the call that
cold-started the instance (the run that paid for the warm-up) and cleared
afterwards, so later calls report only their own lines. If that run's connection
has ended, nobody gets it. Runs that joined a cold start that fails get its error
without the output.

### 5.7 Completion payloads

`RunCompletionPayload`:

| Field           | Encoding                      | Notes                                                                                                                                                                                                                                                                                                                                                                               |
| --------------- | ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `runId`         | `u32`                         | Run being completed — the `runId` of the `Run`/`PrefixRun` this answers, echoed on every completion path. **Load-bearing, not advisory:** the host rejects a `Result` whose `runId` is not the one it sent, with `ERR_PROTOCOL_DESYNC`, and destroys the connection.                                                                                                                |
| `slotAllowance` | `u32`                         | Runs the runtime is currently granting the host, derived from the shape of the work it is serving. `0` = no opinion: none yet, or several members share the runtime and `SlotLimit` carries the number (§5.17). The host admits while its in-flight count is below this and queues the rest; an explicit `maxConcurrentRuns` ignores it. Advisory: the runtime does not enforce it. |
| `ok`            | `bool`                        | Success or failure.                                                                                                                                                                                                                                                                                                                                                                 |
| `success`       | `Optional<RunSuccessPayload>` | Present when `ok = true`.                                                                                                                                                                                                                                                                                                                                                           |
| `failure`       | `Optional<RunFailurePayload>` | Present when `ok = false`.                                                                                                                                                                                                                                                                                                                                                          |

`RunSuccessPayload`:

| Field             | Encoding                 | Notes                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ----------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `exports`         | `ValueBlob`              | One blob holding a flat object: `default` plus named exports as direct properties. For a run that carried a `call` (§5.2) this is the called function's return value instead — the host knows which it asked for, so the slot needs no tag.                                                                                                                                                                                                                                                                                                                |
| `skippedExports`  | `List<String>`           | Export names absent from `exports` because their value cannot cross (a function, a Promise in any state — the export path never awaits — or a failed serialization). Skipping is never fatal. Always empty for a call run.                                                                                                                                                                                                                                                                                                                                 |
| `stdout`          | `List<String>`           | Captured stdout log lines.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `stderr`          | `List<String>`           | Captured stderr log lines.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `durationMs`      | `f64`                    | Complete wall-clock, dispatch → processed conclusion; engine time for co-resident runs counts too. May exceed the `wallTimeMs` limit, which caps `wallTimeMs` below instead (DESIGN.md §4.1).                                                                                                                                                                                                                                                                                                                                                              |
| `wallTimeMs`      | `f64`                    | The run's own logic time: execution + async waits, each wait counted until its answer arrived; engine time excluded. `cpuTimeMs ≤ wallTimeMs ≤ durationMs`.                                                                                                                                                                                                                                                                                                                                                                                                |
| `cpuTimeMs`       | `f64`                    | CPU burned during the run's own turns, on whichever loop thread ran each; bridge waits excluded, as is time descheduled while co-resident runs hold the cores.                                                                                                                                                                                                                                                                                                                                                                                             |
| `bridgeCalls`     | `List<BridgeCallRecord>` | One record per bridge call attempt, in attempt order.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `memoryBytes`     | `Optional<u64>`          | Objects plus buffers the run's isolate holds after the run: `used_heap_size + external_memory`, read without a GC first, so it can include garbage, except in two cases, read after a collection: the run ended over the hard line, or a warm call ended over the soft line because of buffers (its heap alone at or under it); excludes compiled code and V8 bookkeeping. Absent when the run was refused before it reached an isolate or its result was too large to send; `0` when no reading could be taken (the instance died or its warm-up failed). |
| `backgroundFlags` | `u8`                     | Post-Result flags: bit 0 = `waitUntil` work pending, bit 1 = outbound stream bodies open. Nonzero = the run stays routed and a `RunComplete` (§5.8) follows. Wire-compatible with the former `backgroundPending` bool.                                                                                                                                                                                                                                                                                                                                     |

`RunFailurePayload`:

| Field         | Encoding                 |
| ------------- | ------------------------ |
| `error`       | `RunErrorPayload`        |
| `stdout`      | `List<String>`           |
| `stderr`      | `List<String>`           |
| `durationMs`  | `f64`                    |
| `wallTimeMs`  | `f64`                    |
| `cpuTimeMs`   | `f64`                    |
| `bridgeCalls` | `List<BridgeCallRecord>` |
| `memoryBytes` | `Optional<u64>`          |

`BridgeCallRecord` — per-call metadata (names, timing, sizes; never payloads):

| Field           | Encoding | Notes                                                                                                                                                                                                                                   |
| --------------- | -------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `name`          | `String` | Public call name, resolved by the runtime: plain globals as-is (`fetch`), shims under their public name, host-module import leaves as `<specifier>.<path>` with the path dot-joined (display only; a key may contain dots).             |
| `startMs`       | `f64`    | Offset from run start (same clock as `durationMs`).                                                                                                                                                                                     |
| `durationMs`    | `f64`    | Round-trip the sandbox waited; time-until-run-end for calls that never settled.                                                                                                                                                         |
| `argBytes`      | `u32`    | Serialized args blob size in bytes — what `maxBridgeCallBytes` is enforced against.                                                                                                                                                     |
| `responseBytes` | `u32`    | Serialized response value size in bytes (the blob); `0` on handler error or unsettled.                                                                                                                                                  |
| `callId`        | `u32`    | The `BridgeCall` frame's callId; `0xFFFFFFFF` for blocked attempts, which never got one. Lets the client mark calls it skipped after an abort as `dropped`.                                                                             |
| `outcome`       | `u8`     | `0` ok (response reached the sandbox); `1` blocked runtime-side (limit, oversized payload, function argument, invalid import handle, failed write), never sent; `2` the host answered with an error; `3` unanswered when the run ended. |

`RunErrorPayload`:

| Field     | Encoding               | Notes                                                                                                                                                                                                                                                                                                                                                                                                       |
| --------- | ---------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `code`    | `String`               |                                                                                                                                                                                                                                                                                                                                                                                                             |
| `name`    | `String`               |                                                                                                                                                                                                                                                                                                                                                                                                             |
| `message` | `String`               |                                                                                                                                                                                                                                                                                                                                                                                                             |
| `stack`   | `Optional<String>`     | Always absent host → sandbox (BridgeResponse).                                                                                                                                                                                                                                                                                                                                                              |
| `fields`  | `Optional<ValueBlob>`  | Own-enumerable props beyond `name`/`message`/`stack`, as one object.                                                                                                                                                                                                                                                                                                                                        |
| `reset`   | `Optional<ResetInfo>`  | Present only for `ERR_INSTANCE_RESET` (below).                                                                                                                                                                                                                                                                                                                                                              |
| `stage`   | `u8`                   | `1` when the cold start this run paid for failed with one of the prefix's own, repeatable errors (`ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`, `ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE`), i.e. the run that breaks the prefix; `0` for run code and for load-dependent cold-start failures (`ERR_WARMUP_LIMIT`, `ERR_MEMORY_LIMIT`). Only a `PrefixRun` completion ever carries `1`. |
| `cause`   | `Optional<ErrorCause>` | Present only for `ERR_PREFIX_BROKEN`: the stored cold-start failure (below).                                                                                                                                                                                                                                                                                                                                |

`ErrorCause` (the `ERR_PREFIX_BROKEN` extra — the failure that broke the prefix, without its `fields`):

| Field     | Encoding           |
| --------- | ------------------ |
| `code`    | `String`           |
| `name`    | `String`           |
| `message` | `String`           |
| `stack`   | `Optional<String>` |

`ResetInfo` (the `ERR_INSTANCE_RESET` extras):

| Field          | Encoding | Notes                                                                                                                                                                                                                                                          |
| -------------- | -------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cause`        | `u8`     | `0 = cpu`, `1 = memory`, `2 = abort`, `3 = internal`, `4 = wall`, `5 = unsupported` (the culprit called dynamic `import()`).                                                                                                                                   |
| `culpritRunId` | `u32`    | The wire run id of the run whose mid-execution interruption reset the shared instance; the same for all its victims of the same member. `0` = no run (the instance retired while idle), or a run of another member (§5.1), whose ids mean nothing to this one. |

`PrecompileResultPayload`:

| Field       | Encoding                    | Notes                                                                                                                                            |
| ----------- | --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| `requestId` | `u32`                       | Echo of the `Precompile`'s correlation id.                                                                                                       |
| `ok`        | `bool`                      | Success or failure.                                                                                                                              |
| `error`     | `Optional<RunErrorPayload>` | Present when `ok = false`: `ERR_PREFIX_ID_TAKEN`, or `ERR_INTERNAL` for a key that does not match (§5.2). The runtime stores without evaluating. |

### 5.8 RunComplete payloads

Sent exactly once, as the final frame of a run whose `Result` carried
nonzero `backgroundFlags` — after the post-Result phase (the `waitUntil`
grace work AND any outbound streams) ends. Grace telemetry only: the run's
own numbers already shipped on the `Result`; outbound-stream pull CPU is
included in this frame's `cpuTimeMs` (it is post-Result execution).

`RunCompletePayload`:

| Field         | Encoding                                | Notes                                                                                                             |
| ------------- | --------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `runId`       | `u32`                                   | The run being completed; checked by the host like the Result's.                                                   |
| `status`      | `u8`                                    | `0 = settled` (all work finished), `1 = truncated` (budget or host abort), `2 = failed` (a registered rejection). |
| `durationMs`  | `f64`                                   | Complete grace wall time (after the Result shipped).                                                              |
| `wallTimeMs`  | `f64`                                   | The grace phase's own logic time — same rule as the run's `wallTimeMs`.                                           |
| `cpuTimeMs`   | `f64`                                   | CPU burned during grace — metered separately from the run's.                                                      |
| `stdout`      | `List<String>`                          | Console lines written during grace.                                                                               |
| `stderr`      | `List<String>`                          |                                                                                                                   |
| `bridgeCalls` | `List<BridgeCallRecord>`                | Bridge calls **attempted** during grace (a call attempted pre-settle ships on the Result's records).              |
| `error`       | `Optional<String name, String message>` | The first rejection (`status = 2`), or the fatal error ending a truncated phase, when one exists.                 |

Between the `Result` and the `RunComplete` the connection still belongs to
the run: grace-time `BridgeCall`/`BridgeResponse` traffic flows exactly as
during the run, and the host must not start a new run on the slot until the
`RunComplete` arrives. This post-Result phase is also where outbound stream
bodies live (§5.5).

A `RunComplete` too large to frame is substituted by a minimal one — same
`runId` and `status`, empty telemetry, and an error naming the substitution —
mirroring the oversize recovery `Result` frames have, so an oversized grace
report costs its telemetry, never the connection. The carried error strings
are additionally capped at the runtime (256-byte name, 2048-byte message).

### 5.9 Stats payloads

A `Stats` request has an **empty payload** and is answered with exactly one
`StatsResult` frame — a point-in-time snapshot of the warm registry.
`activeRuns` is that of the member that asks; everything else is the whole
runtime's. Those counts are mutually consistent (taken under one registry lock)
but stale the moment they are sent: diagnostics, not synchronization. The host sends
`Stats` on a dedicated control connection outside its run pool, so a
snapshot answers even while every run slot is busy.

`StatsPayload`:

| Field             | Encoding            | Notes                                                                                                                 |
| ----------------- | ------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `activeRuns`      | `u32`               | The member's runs, on all its connections, until their `Result` or `RunComplete`; a supervisor's on this connection.  |
| `warmBusy`        | `u32`               | Warm instances currently serving at least one run.                                                                    |
| `warmIdle`        | `u32`               | Idle warm instances ready for reuse.                                                                                  |
| `idleMemoryBytes` | `u64`               | Summed `memoryBytes` of the idle instances, each measured after its last call (or after the idle settle).             |
| `warmBudgetBytes` | `u64`               | The mark the registry sheds against (`--warm-budget-bytes`, or derived when absent). Never 0.                         |
| `rssBytes`        | `u64`               | The runtime process's own resident set size at snapshot time — the signal both capacity lines act on. 0 = unreadable. |
| `hardLineBytes`   | `u64`               | The isolate admission line: 90% of (container limit − host reserve). 0 = no container limit readable, line disabled.  |
| `underPressure`   | `u8`                | 1 while the shedding latch is held: RSS reached `warmBudgetBytes`, not yet back at 4/5 of it.                         |
| `prefixes`        | `List<PrefixStats>` | Per-prefix instance counts, sorted by prefix id; one entry per id.                                                    |

`PrefixStats`:

| Field      | Encoding   | Notes                                    |
| ---------- | ---------- | ---------------------------------------- |
| `prefixId` | `PrefixId` |                                          |
| `idle`     | `u32`      | Idle instances of this prefix.           |
| `busy`     | `u32`      | Instances of this prefix serving a call. |

Both counts are sums over the versions of the id (§5.3).

### 5.10 ListPrefixes payloads

A `supervisor` peer (§5.1) asks which prefixes the runtime holds. Node never
sends it.

`ListPrefixesPayload`:

| Field       | Encoding | Notes                                               |
| ----------- | -------- | --------------------------------------------------- |
| `requestId` | `u32`    | Correlation id, echoed on the `ListPrefixesResult`. |

Anything after `requestId` is a malformed payload and closes the connection.

`ListPrefixesResultPayload`:

| Field       | Encoding                    | Notes                                                                                                                 |
| ----------- | --------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `requestId` | `u32`                       | Echo of the request's correlation id.                                                                                 |
| `ok`        | `bool`                      | Success or failure.                                                                                                   |
| `error`     | `Optional<RunErrorPayload>` | Present when `ok = false`: `ERR_INTERNAL` (below).                                                                    |
| `prefixes`  | `List<PrefixInfo>`          | Present only when `ok = true`: every version in the runtime's store, sorted by id bytes, then by hash and heap lines. |

`PrefixInfo`:

| Field          | Encoding   | Notes                                                                       |
| -------------- | ---------- | --------------------------------------------------------------------------- |
| `id`           | `PrefixId` | The host-chosen id (§5.3).                                                  |
| `hash`         | 16 bytes   | The code hash the runtime recomputed at `Precompile` (§5.2).                |
| `state`        | `u8`       | `0 = live`, `1 = broken` (its cold start failed; the cause is not carried). |
| `memoryMb`     | `u32`      | The prefix's resolved soft heap line, set at `Precompile` (§5.2).           |
| `hardMemoryMb` | `u32`      | The prefix's resolved hard heap line.                                       |

The list is copied under the store lock and encoded after it, so it is one
consistent snapshot, stale the moment it is sent. A version is listed once,
however many members hold it, and exactly while one does: a disposed one is
gone at once. No code, no key
(every `Hello` reports the key, §5.1) and no instance data are carried.

**The role rule.** The runtime checks the role the peer declared at
`Authenticate`. A `node` peer gets `ok = false` with `ERR_INTERNAL`
("ListPrefixes needs the supervisor role"); the runtime logs one line, and
the connection stays usable for every other frame.

**Size.** There is no paging. A list whose frame would exceed the frame
ceiling (§2) is answered with `ok = false` and `ERR_INTERNAL` ("prefix list
too large") instead.

### 5.11 StatsPush payloads

The runtime pushes a `StatsPush` to every `supervisor` peer (§5.1): the
first after its `Hello` and before any other frame, then one a tick
(`--tick-ms`, default 250) after the previous one was queued on the
connection. A `node` peer never gets one. Nothing answers it.

`StatsPushPayload`:

| Field         | Encoding        | Notes                                                                                                                                                                                                                    |
| ------------- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `rssBytes`    | `u64`           | The runtime process's own resident memory, in bytes: `rssBytes` of `StatsPayload` (§5.9). 0 = unreadable.                                                                                                                |
| `idleBytes`   | `u64`           | Memory held by the idle warm instances, in bytes: `idleMemoryBytes` of `StatsPayload`, each measured after its last call (or after the idle settle). Not a share of `rssBytes`: evicting them all may free more or less. |
| `maxCapBytes` | `u64`           | The largest hard memory line (`hardMemoryMb`) among the `instances`, in bytes. One without a line (0) adds nothing. 0 = none has one.                                                                                    |
| `instances`   | `u32`           | Isolates the child has admitted and still holds: warm instances, idle or busy, and running one-offs. `oneoffRunning + warmBusy + warmIdle` of `StatsPayload`.                                                            |
| `running`     | `u32`           | Runs in flight: one-offs and calls on warm instances, `oneoffRunning + warmRuns` of `StatsPayload`; plus runs whose `Run` or `PrefixRun` is still arriving in pieces (§5.14).                                            |
| `idleMs`      | `u32`           | How long no run has been in flight, in ms, saturating: since the last one ended, or since the runtime started when none has run yet. 0 while `running` is not 0.                                                         |
| `turns`       | `List<TurnAge>` | One entry per loop thread in a turn now, any order.                                                                                                                                                                      |
| `status`      | `String`        | A short text for people: "draining" once the child is drained (§5.12), else "under memory pressure" while `underPressure` of `StatsPayload` is 1, else "ok". At most 256 bytes.                                          |

The values are read when the push is built: the five after `rssBytes`
together, `rssBytes` and `turns` just before and after them. They follow
the child's bookkeeping, not V8's: an admitted run counts while it still
waits for a core and its isolate does not exist yet, and a dropped idle
instance stops counting at once, its memory freed shortly after. A one-off
counts until its isolate is gone: just before its result is sent, or shortly
after when the result goes out first. A prefix call on an unpooled instance
(the warm budget was shedding) counts as a one-off, but only until just
before its answer is sent. A run that came in pieces can count twice for the
moment in which it starts.

`idleMs` restarts with every run that ends, also one that started and ended
between two pushes. Background work after a result (`waitUntil`) is not
idle: the run is in flight until that work ends. A refused run does not
count: it never was in flight. One admitted and then aborted before its
first turn was, and restarts it. While a run arrives in pieces `idleMs` is 0;
one dropped before all of it came does not restart it.

`TurnAge`:

| Field       | Encoding | Notes                                                                                                                                                                                                                                                                                                                                         |
| ----------- | -------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ageMs`     | `u32`    | How long the turn has run, saturating.                                                                                                                                                                                                                                                                                                        |
| `wallCapMs` | `u32`    | How long that turn may run, from its start: the run's wall deadline. A turn without one (background work, or before the limits are set) takes the largest of its CPU limit, 30 000 and the wall caps of the turns running now. Once the run's limits are cleared, the largest of the cap it had, 30 000 from that moment and those wall caps. |

A thread whose turn is older than its `wallCapMs` plus a margin counts as
stuck. A healthy one can pass it too: in one long native call, which no limit
interrupts, or without a wall deadline on a machine so busy that it gets
little CPU time.
The pushes come from their own thread, so they keep arriving while every
loop thread is busy. A push waits behind the frames already queued on its
connection, but at most behind one piece of each large run message (§5.14),
so a peer that reads slowly gets pushes late, several at once,
each with the values of its own tick. As with any other frame, the connection
ends when it takes no bytes for 5 seconds, or when a push waits too long for
room in its 16 MiB outbound queue.

`status` is for diagnostics only: its text may change at any time, and
nothing may decide from it. `turns` and the numbers are the part for
programs. A reader accepts any UTF-8 text of at most 256 bytes; a longer
one, or anything after it, is a malformed payload.

### 5.12 Drain and Revoke payloads

Both are for a `supervisor` peer (§5.1).

`DrainPayload`: `u32 requestId`; anything after it is a malformed payload
and closes the connection.

`DrainResultPayload`:

| Field       | Encoding | Notes                                                                                                             |
| ----------- | -------- | ----------------------------------------------------------------------------------------------------------------- |
| `requestId` | `u32`    | Echo of the request's correlation id.                                                                             |
| `status`    | `u8`     | `0 = drained`, `1 = busy` (runs were in flight; nothing changed), `2 = refused` (a `node` peer; nothing changed). |

`drained` means no run was in flight in the whole child (one-offs and
calls on warm instances, background work included) and none was arriving: a
`Run` or `PrefixRun` in pieces (§5.14) counts from its first piece until the
run started or the message was dropped. From then on:

- every fresh run (`Run`, `PrefixRun`) on any connection is refused with
  `ERR_CAPACITY_CPU` ("this child is draining and takes no new runs"), an
  unknown prefix included; only a `Run` with a wrong key still gets the key's
  error. The host knows the refusal by this text, closes its connections to the
  child and sends the run once more, to the next child, unless it carries a
  streamed body, whose start may be read already;
- a new connection, a supervisor's included, is closed before its handshake;
  one that has not authenticated yet counts as new: it is closed once it
  authenticates or its handshake times out (a wrong version or probe may
  still get its error `Hello`), and the exit does not wait for it;
- once the answer to every such `Drain` is written, or cannot be because its
  connection failed, the child exits with status 0 as soon as no `node`
  connection is open and what was queued for them is written; supervisor
  connections do not keep it up.

A supervisor that sent runs itself reads their results before it drains: a
run's slot frees just before its final frame is written, so a drain in
that gap can exit before the frame goes out.

A later `Drain` is answered `drained` again, unless the child has exited.

A `Drain` or `Revoke` from a supervisor that a higher incarnation has
replaced (§5.1) does nothing, even when it was read before the replacement;
its connection closes, and such a `Drain` gets no answer.

`RevokePayload`:

| Field  | Encoding   | Notes                                     |
| ------ | ---------- | ----------------------------------------- |
| `id`   | `PrefixId` | The prefix to drop.                       |
| `hash` | 16 bytes   | Only versions with this hash are dropped. |

Every version with this id and hash, whatever its heap lines, is dropped for
all its holders, as by `DisposePrefix`: calls already admitted finish, later calls get `ERR_PREFIX_UNKNOWN`. Another hash or
an unknown id changes nothing. There is no answer; frames on one connection
are handled in order, so the answer to any later control frame (a
`ListPrefixes`, say) shows the revoke done. A `node` peer's `Revoke` is
logged and ignored. A malformed `Revoke` closes the connection of either
peer.

### 5.13 Started payloads

`Started` is one `u32 runId`. The runtime sends it at most once per run,
right before the first sandbox code it executes for that run: the module of a
one-off, the function a `PrefixRun` calls, or the prefix itself when this run
cold-starts the instance. Compiling and linking execute nothing, so a syntax
error or a missing module ends a run without one, unless a string or shim
global of the run was evaluated before its module compiled. A run that joins an
instance another run is starting gets its own frame only when its own call
begins. On a running instance the frame precedes the lookup of the export and
the decoding of the arguments, so a call that fails there has one too.

The code runs only after the socket has taken the whole frame, so the frame
outlives a crash that follows it. If the frame cannot be written, the run
executes nothing.

When the frame has to queue behind earlier output of the connection, because
the host reads slowly, only that run waits. It waits for the piece being
written and the messages queued before it, at most one piece of each large one
(§5.14), never for a whole large value of another run. It uses no core, and it
keeps counting as accepted: it holds its place among the waiting runs, its
memory and its run id, and a `Drain` answers `busy`. The run's time limits
start with its code, setup and compiling included. The wait before it has no
limit of its own while the host keeps reading; a connection on which nothing
moves for 5 s is closed, as for any other frame. An abort (`Terminate`) ends
the wait at once, and so does the end of the run's instance. The runtime then
takes the queued frame back, so the `Result` comes without one. If the frame
was already being written, it may still go out; the host then reports `started:
true`.

The host reports the frame as `started` on failed and aborted results.
`started: false` is a promise that no sandbox code ran, so the host says it
only with proof:

- the `Result` came, was readable, and no `Started` before it;
- the run was never sent: refused or aborted in the host's queue, no
  connection, or a write that failed before the whole frame got out;
- the runtime's end of the connection closed, everything it had sent was
  read, and no `Started` was among it.

Every other loss is `started: true`: the host closed the connection itself,
a write failed with frames possibly unread, or the frames stopped making
sense.

### 5.14 Pieces

One large message would hold the connection until all of it is written. So a
run message whose frame `length` would exceed 65536 travels as several
`Piece` frames, and other runs' messages go in between. One of 65536 or less
is always one ordinary frame.

| Direction | Split When Longer                                                  | Never Split                                             |
| --------- | ------------------------------------------------------------------ | ------------------------------------------------------- |
| TS → Rust | `Run`, `PrefixRun`, `BridgeResponse`, `StreamEnd`, `StreamCancel`  | `StreamChunk` (its data has a cap of 65536), all others |
| Rust → TS | `BridgeCall`, `Result`, `RunComplete`, `StreamEnd`, `StreamCancel` | `StreamChunk`, `ListPrefixesResult`, all others         |

**`Precompile` is not split.** It is no run message; a large one is one frame
of up to 64 MiB and holds the connection until it is written. It counts in the
64 MiB sum below, so it starts only when it fits.

`PiecePayload`:

| Field   | Encoding              | Notes                                                                          |
| ------- | --------------------- | ------------------------------------------------------------------------------ |
| `runId` | `u32`                 | The run the message belongs to.                                                |
| `left`  | `u32`                 | Bytes of the message still to come, this piece's included; the total at first. |
| `data`  | the rest of the frame | The next bytes of the message.                                                 |

The data of all pieces, joined, is the body of the ordinary frame: its type
byte, then its payload. Every piece but the last carries exactly 65527 bytes,
which makes its frame `length` 65536; the last carries what is left. Once the
last piece is there, the message is handled like any other frame.

**Order.** A run has at most one message in pieces per direction. Its later
messages in that direction wait until that one is out; only `Terminate` goes
ahead. From the runtime this holds for every run message, `Started` included.
Messages in pieces of several runs take turns, one piece each, and other runs'
ordinary messages and control messages go in between.

**The 64 MiB sum.** The totals of all messages begun and not finished, per
connection and direction, add up to at most 64 MiB. A message that does not
fit waits, and its run's later messages with it. One the receiver throws
away counts until its last or empty piece, so both sides compute the same sum.

TS → Rust, a whole frame with a `length` over 65536, in practice a
`Precompile`, counts too: the host starts it only when its `length` and the
totals begun add up to at most 64 MiB. The runtime checks this once it has
read the `length`, before it takes the payload. A `StreamChunk` never counts
and never waits for room, although a full one has a `length` of 65549. The
runtime therefore does not count a whole frame of up to 65549 bytes.

**Who goes first.** Once a large message waits for room, no later large one
starts before it, in either direction. So each gets its turn. Those begun go
on, and messages of 65536 bytes or less and every `StreamChunk` still go in
between. A longer whole frame from the runtime, in practice a
`ListPrefixesResult`, does not count in the sum, so it takes no room from a
waiting message and may go ahead of it.

**Dropping a message (TS → Rust only).** A piece without data and with
`left = 0` says that the begun message is dropped. The runtime frees it and
answers nothing; after a dropped `Run` or `PrefixRun` no `Result` comes. The
host then sends nothing more for that run id, except a `Terminate`. The
runtime never sends an empty piece.

**A run that is gone.** The runtime throws away a `BridgeResponse`,
`StreamEnd` or `StreamCancel` in pieces for a run it does not know, as it
does with ordinary late frames. When a run ends with half such a message
there, those bytes are freed at once and the rest is thrown away as it
arrives. The connection stays.

**A lost connection.** When the socket ends with neither the last nor an empty
piece sent, every half message is gone with it, and the runs fail as in §6.
Half a message has no time limit of its own.

**Corrupt pieces** close the connection, on either side:

- a payload shorter than 8 bytes;
- a first piece whose message type is not split in that direction, or whose
  total is 65536 or less, or over 64 MiB, or whose `runId` differs from the
  run id at the start of the message's payload;
- a first piece that takes the sum above over 64 MiB;
- for the runtime, a whole frame of more than 65549 bytes that does so;
- a `left` that does not continue the run's message;
- more data than `left`, or any other data length than the rules above give;
- an empty piece for a run with no message begun; for the host, any;
- an ordinary frame of a run whose message in that direction is begun and not
  finished, one being thrown away included; only `Terminate` may come.

A receiver holds memory only for bytes that arrived, never for an announced
total. A `Piece` is taken only after the handshake, from peers of either role.

### 5.15 Grant payload

A `supervisor` peer (§5.1) tells the runtime how much memory it may hold.
`GrantPayload`:

| Field      | Encoding | Notes                                                                                                                        |
| ---------- | -------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `maxBytes` | `u64`    | The ceiling: the runtime's own RSS, the caps of isolates still starting and the new isolate's cap together may not cross it. |
| `leaseMs`  | `u32`    | How long the grant holds, counted from when the runtime reads it. 0 = over at once.                                          |

The last grant wins. While one is held, a run that needs a new isolate is
refused with `ERR_CAPACITY_MEMORY` if it would cross the ceiling, or if the
lease ran out; nothing ran. An uncapped run (`memoryMb: 0`) is refused once
RSS plus the caps still starting is at or above the ceiling. Reuse of a warm
instance and joining one are never refused by a grant, and nothing that runs
is ended. The next grant lifts a lapsed lease. The runtime's own lines (§7,
`ERR_CAPACITY_MEMORY`) hold as well, and are the only ones as long as no
grant came.

The RSS is all memory of the process, not only V8's. It is compared when an
isolate is to be created; memory that existing instances take later is not
held back.

There is no answer. Frames on one connection are handled in order, so the
answer to a later frame on the same connection shows that the grant was set,
for runs on every connection; a short lease may be over by the time the
answer is read. Where the runtime cannot read its RSS, only the lease and a
ceiling of 0 hold.
A `node` peer's `Grant` is logged and ignored. A malformed one closes the
connection of either peer, and so does one from a supervisor that a higher
incarnation has replaced; neither changes anything.

### 5.16 Shed payload

A `supervisor` peer (§5.1) asks the runtime to give memory back.
`ShedPayload`:

| Field         | Encoding | Notes                                                             |
| ------------- | -------- | ----------------------------------------------------------------- |
| `targetBytes` | `u64`    | How much to free, counted as in `idleBytes` (§5.11). 0 = nothing. |

The runtime drops idle warm instances, in the order in which it drops them at
its own memory budget, until those dropped held `targetBytes` together or none
is idle, but at most as many as were idle when it began. An instance with a
run in flight stays, and so does every prefix: a later call starts a new
instance.

There is no answer. The instances are gone from the counts of a `StatsPush`
whose values were read after the last drop; their memory leaves `rssBytes`
once their isolates are disposed, which can be a push or more later, and by
another amount than was counted.

A `node` peer's `Shed` is logged and ignored. A malformed one closes the
connection of either peer, and so does one that arrives from a supervisor that a
higher incarnation has already replaced; neither changes anything. If the
supervisor is replaced while the runtime drops instances for it, at most the drop
already under way finishes; then the runtime stops and closes its connection.

### 5.17 SlotLimit payload

While several members (§5.1) are connected, the runtime splits the number of
runs it grants between them (DESIGN.md §6.4.2) and tells each `node` member
that is not `pinned` its part. `SlotLimitPayload`:

| Field    | Encoding | Notes                                                                                                      |
| -------- | -------- | ---------------------------------------------------------------------------------------------------------- |
| `limit`  | `u32`    | Runs the member may have in flight, over all its connections. At least 1.                                  |
| `shared` | `u8`     | 1: this is a part, and only `SlotLimit` counts from now on. 0: the member is alone, `Result`s count again. |

It comes unasked on any one connection of the member, at any time after the
`Hello`: when a second member connects, when the part changed by an eighth of
the last number, rounded down, or more, and once with `shared = 0` when the others are gone. If the connection
that carried the last one ends, the runtime sends it again on another. A host
ignores one that arrives on a connection it has begun to close: a newer one may have
come on another.

After `shared = 1` the host ignores `slotAllowance` of every `Result`: one from
before, on another connection, can arrive later. That ends with `shared = 0`,
with another runtime process, and when all connections of the member may have
ended at some moment, since the runtime has forgotten the member then. A member
that was always alone gets no `SlotLimit`. Like `slotAllowance` it is advisory:
the runtime refuses no run because of it. There is no answer.

---

## 6. Session lifecycle

Connections are **multiplexed**: any number of runs may be in flight on one
connection at once, and every run-scoped frame in both directions leads
with the wire run id it belongs to — the runtime's demux and the host's
router both route by that id alone. The TypeScript `Runtime` admits runs
through a slot pool (`maxConcurrentRuns`, an admission number decoupled
from sockets) and shares connections up to an internal per-run-count cap,
opening another lazily only when every open connection is at the cap and
reusing them for the process lifetime — plus one dedicated control
connection used only for `Stats`, kept outside the pool so a snapshot
answers even while every run slot is busy. `Stats` is legal on any
authenticated connection (the runtime serves it in the top-level message
loop), but the host never sends it on a run connection.

```txt
TS (one shared connection)            Rust (one-offs and warm instances
│                                       on `cores` loop threads)
│                                       │
│──── Authenticate ────────────────────▶│  version + V8 format check
│◀─── Hello ────────────────────────────│  handshake accepted (or refused)
│                                       │
│──── Run (run 1) ─────────────────────▶│  create or restore isolate
│──── PrefixRun (run 2) ───────────────▶│  concurrent — routed by run id
│                                       │
│◀─── Started (run 1) ──────────────────│  sent before the code runs
│◀─── Started (run 2) ──────────────────│
│◀─── BridgeCall (run 2) ───────────────│  sandbox called configured host fn
│◀─── BridgeCall (run 1) ───────────────│  frames interleave, never mid-frame (§5.14)
│──── BridgeResponse (run 1) ──────────▶│  TS handler result/error
│◀─── Result (run 1) ───────────────────│  run 1 over; run 2 unaffected
│──── BridgeResponse (run 2) ──────────▶│
│◀─── Result (run 2) ───────────────────│
```

A run whose `Result` reports nonzero `backgroundFlags` is not over: it
stays routed on its connection while `waitUntil` background work runs
and/or an outbound body streams — post-Result `BridgeCall`/`BridgeResponse`
and stream traffic included — until exactly one `RunComplete` frame ends
it. The host resolves the caller and frees the run's admission slot at the
`Result` (that is the point of the feature); the post-Result frames ride
the shared connection beside other runs'.

Sharing widens the failure unit from one run to one connection, by design
and bounded by the per-connection cap: a corrupt or unattributable frame
(protocol desync), a stalled outbound socket, or a HARD-aborted run whose
`Terminate` the runtime failed to answer within the host's fallback window
kills the CONNECTION — every run in flight on it gets a failed result
(`ERR_PROTOCOL_DESYNC` for a desync, otherwise `ERR_CHILD_UNREACHABLE`; the
aborted run itself stays aborted) and its slot frees. Instances are never tainted by
connection death (nothing was interrupted mid-JS), and other connections
are unaffected. The fallback case is deliberate: the runtime answers a
hard `Terminate` in well under the window unless the child is wedged, and a
wedged child had already doomed every run on the connection. SOFT
`Terminate`s arm no fallback: a soft abort is a request delivered at the
run's next turn boundary, and a run executing a synchronous stretch
legitimately cannot answer one until its own limits end the
turn — tearing the connection down for that would fail co-resident runs of
a healthy runtime.

`Terminate` semantics (`mode` byte): **soft** (`0`, the default abort) is
routed to the run like any other frame and lands at a turn boundary — a
suspended or queued run is abandoned on the spot, an executing turn
finishes first. Nothing is ever interrupted mid-JS, so the instance is
never tainted and co-residents are untouched; the abandoned run's
continuations are simply never driven again and its `Result` carries
`ERR_ABORTED` with the real telemetry collected so far. **Hard** (`1`, the
opt-in escalation) additionally terminates the run's turn if it is
executing at that moment: the kill records its reason before interrupting,
the culprit's `Result` is `ERR_ABORTED`, and the mid-JS interruption taints
the instance — co-resident runs fail with `ERR_INSTANCE_RESET` (cause
`abort`, the culprit's run id, `0` for runs of other members). A hard `Terminate` for a run that is not
executing degrades to the soft abandon.

The host drops a `Run`, `PrefixRun` or answer it no longer wants to finish
with an empty piece (§5.14). A run whose own message was not all sent has not
started, so its abort needs no `Terminate`.

`Precompile` uses the same authenticated connection but is not a run. It
boots no isolate and evaluates nothing: the runtime stores the **source and
declared shape** under the host's `PrefixId` and answers inline on the connection's
reader thread. A broken prefix fails the first `PrefixRun` that cold-starts
an instance, with the prefix's own code. There is no runtime snapshot (V8
cannot create startup snapshots safely in a live multi-isolate process; see
DESIGN.md on the removal).

`PrefixRun` is served by **warm instances**: the runtime keeps a
registry of resident isolates per prefix version (§5.3), each served turn by turn by the
shared core loops. The first run cold-starts an instance (prefix evaluated under the
warm-up budget, never billed to the triggering run); later runs reuse it and
skip isolate boot and prefix evaluation entirely. This is invisible on the
wire — the frames are identical warm or cold; only `memoryBytes` on the
Result reflects it. Instances are discarded on taint (any fired guard, a hard abort's
mid-turn kill, fatal bridge error), on `DisposePrefix`, and by scored eviction
under memory pressure: there is no instance-count cap, only the RSS mark
(`--warm-budget-bytes`). At/above the mark the runtime evicts idle
instances by `memoryBytes × idleTime` and stops admitting new warmth until RSS
falls back to 4/5 of the mark, so a `PrefixRun` with no idle instance
available runs on a fresh one-off isolate instead of pooling another. Idle
instances can therefore outnumber concurrent runs, and their number follows
memory rather than the pool size. State inside one instance survives between
its calls as a cache, never a guarantee; instances of one prefix share no
state with each other. One-off `Run` frames always get a fresh isolate.

**When the process dies.** Every connection ends at once, and a run in flight
fails with `ERR_CHILD_CRASHED`. A dying process closes its sockets before its
exit is reported, so the host waits up to 500 ms for the exit, once per
connection, and up to 5 s while the supervisor is being replaced (§9). If it does not come, the runs fail with `ERR_CHILD_UNREACHABLE`.
There is no wait when the host closed a connection that still worked. The next
process knows nothing of the old one: before the first `PrefixRun` of a prefix
the host sends its `Precompile` again, with the same bytes but the `requestId`,
and waits for the answer. If the descriptor token is another one by then (§9), the
brand keys in it change too, and `hash` with them. It does the same when the
process lives on but every
connection to it may have ended at some moment, since the process dropped the
prefix then (§5.1). If the host learns of that only from an `ERR_PREFIX_UNKNOWN`,
it prepares again and sends the `PrefixRun` once more, unless it has a streamed body.

**Closing a connection.** A host that is done with a connection (sandbox
dispose, an idle connection reaped by the pool) sends `Close` and then ends
the socket. The runtime ends the session on `Close` without logging, failing
any run still in flight on it exactly as on EOF. A run inside a turn may use 50 ms
more of CPU time, then the turn is aborted as by a hard `Terminate`. A run whose own
code has not started yet, also while its prefix is evaluated for the first time, never
starts it, and the prefix is not marked broken by that. A connection the host tears
down instead (a hard abort that got no answer, a protocol desync, a failed
handshake) ends with no `Close`, as does a host crash. The runtime logs EOF
without `Close` as `connection closed without close frame`, and EOF inside a
frame as a truncated-frame error, so those stay visible.

---

## 7. Error codes

Codes the runtime sends travel in a `RunErrorPayload`; the rows marked
host-detected never cross the wire. `ERR_RESERVED_NAME`,
`ERR_UNDECLARED_BINDING`, `ERR_FROZEN_BINDING`, `ERR_INVALID_REBIND`,
`ERR_PREFIX_DISPOSED` and `ERR_PREFIX_BROKEN` are **setup errors**. The runtime keeps sending
those it detects, but the TS host checks the same rules before
sending, so for it a runtime-sent setup code is a fallback. For a `Run` or
`PrefixRun` the host throws a setup code as an `Error` carrying it, and
returns every other code as a failed result. `ERR_PREFIX_ID_TAKEN` is raised
by the runtime alone, on `Precompile`; the host throws it from `prepare()`.

| Code                                  | Cause                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ERR_USER_CODE`                       | Uncaught exception or rejected top-level await in sandbox JS, in run or prefix code. A syntax error too: `name` is `SyntaxError`, `stack` carries the file and line (`<prefix>` or the prefix `filename` for a broken prefix), and for a source import the message names the specifier.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `ERR_MEMORY_LIMIT`                    | Objects plus buffers (`used_heap_size + external_memory`) were over the isolate's **hard** heap line (`memoryMb` plus its headroom band, or an explicit `hardMemoryMb` — a Runtime-level setting, carried in the heap block of `Run` and `Precompile` by the host) when a turn of the run, or the prefix's evaluation, ended, after a collection; with the heap alone over 1.5 times the line it fails without one. Or earlier, in the middle of a turn: the heap alone reached V8's limit, or the ArrayBuffer memory alone its budget. Crossing the soft line produces no error at all.                                                                                                                                                                                                                      |
| `ERR_CPU_TIMEOUT`                     | Active JS execution exceeded `limits.cpuTimeMs`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `ERR_WALL_TIMEOUT`                    | The run's own logic time (execution + async waits, counted to arrival — the result's `wallTimeMs`) exceeded `limits.wallTimeMs`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `ERR_ABORTED`                         | Host aborted the run (sent `Terminate` after its `AbortSignal` fired).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `ERR_MODULE_NOT_FOUND`                | No module with this specifier in the resolved import set. The message names the specifier, plus the importing module when it is not the run's own code (`Cannot find module 'missing:b' imported from 'src:a'`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `ERR_IMPORT`                          | Any other import failure, with V8's message: a missing named export or another module-linking error. Also a dynamic `import()`, which terminates the run (`dynamic import() is not supported: '<specifier>'`) so sandbox code cannot catch it. A source import that fails to compile is `ERR_USER_CODE`. Arguments V8 itself rejects (`import(Symbol())`) throw catchably instead.                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `ERR_FUNCTION_ARGUMENT_NOT_SUPPORTED` | Function argument attempted to cross the host bridge.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `ERR_EXPORT_NOT_SERIALIZABLE`         | A call's return value (or bridge value) holds something V8 cannot clone — see §4.2. Non-serializable _exports_ are no longer fatal: they are skipped and reported in `skippedExports` (§5.7).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `ERR_CALL_TARGET_NOT_FOUND`           | A `call.exportPath` (§5.2) does not resolve against the module's exports, or resolves to a value that is not callable. The message says which and names the path.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `ERR_EXPORT_TOO_LARGE`                | Encoded exports exceed `limits.maxExportBytes`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `ERR_HOST_BRIDGE`                     | Host global/import handler threw or rejected, uncaught by sandbox code.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `ERR_BRIDGE_PAYLOAD_TOO_LARGE`        | Bridge call payload exceeded `limits.maxBridgeCallBytes`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ERR_BRIDGE_CALL_LIMIT_EXCEEDED`      | Total bridge calls in this run exceeded `limits.maxBridgeCalls`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `ERR_TYPE_NOT_SERIALIZABLE`           | A registered host type cannot cross — an unimplemented tag, or contents that are not self-contained (a body that is not `null`/string/`Uint8Array`, `WebSocket`, `AbortSignal`) — or a graph too deep for V8's deserializer. See §4.4.5.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `ERR_UNDECLARED_BINDING`              | `PrefixRun` attempted to bind a global (of any kind) or import location never declared by `Precompile`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `ERR_RESERVED_NAME`                   | A host global (or bridge stub) uses a name the runtime owns (`console`, `setTimeout`, `Response`, …) and may not shadow, or one of the non-writable `NaN`, `undefined`, `Infinity`, or `__proto__`. Shaped to also cover runtime-owned module specifiers if one ever becomes non-overridable.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `ERR_FROZEN_BINDING`                  | A `PrefixRun` rebind targets a declared location that is frozen with the prefix: a source module, a data leaf, or a data or string global. Only function leaves and bridge stubs can be rebound.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `ERR_INVALID_REBIND`                  | **Host-detected, never sent by the runtime.** A rebind offered a value of the wrong type for its declared location: a function leaf or a function global (plain, bridge or shim) can only be rebound with a function, a host module or object node only with a plain object.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `ERR_PREFIX_DID_NOT_SETTLE`           | Prefix top-level evaluation stayed pending after the microtask queue drained — nothing in the isolate can resolve the awaited promise while a prefix evaluates. Reported on the `PrefixRun` that cold-started the instance.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `ERR_PREFIX_BRIDGE_CALL`              | Prefix code called a bridge callable (bridge global, shim global, or host-import function). The bridge does not exist while a prefix evaluates. Reported on the `PrefixRun` that cold-started the instance.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `ERR_WARMUP_LIMIT`                    | Prefix evaluation (plus the per-instance runtime installs) exceeded its fixed warm-up budget (1 s wall / 1 s CPU, not configurable — Cloudflare's script-startup model). Isolate boot itself precedes the budget. Enforced at instance cold start and reported on the `PrefixRun` that paid for it. Move expensive setup into the handler (lazy init on first call).                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `ERR_PREFIX_DISPOSED`                 | **Host-detected, never sent by the runtime.** The prefix handle was disposed. The runtime answers a prefix it does not hold with `ERR_PREFIX_UNKNOWN`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `ERR_PREFIX_ID_TAKEN`                 | `Precompile` named an id its member holds with another `hash` (`prefix id "<id>" is held with other code`) or other heap lines (`... is held with other memory limits (held: memoryMb 64, asked: memoryMb 128)`, naming `hardMemoryMb` too when it differs). Sent on `PrecompileResult`; the held prefix stays. The host throws it from `prepare()`.                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `ERR_PREFIX_UNKNOWN`                  | `PrefixRun` named a prefix id its member does not hold with this `hash`: never prepared there, disposed, or prepared with other code. Nothing ran, telemetry is zero. A failed result, not a setup error.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ERR_PREFIX_BROKEN`                   | The prefix is broken: an earlier cold start failed with one of the prefix's own, repeatable errors (`ERR_USER_CODE`, `ERR_MODULE_NOT_FOUND`, `ERR_IMPORT`, `ERR_PREFIX_BRIDGE_CALL`, `ERR_PREFIX_DID_NOT_SETTLE`), the runtime dropped the source and kept the failure, and this `PrefixRun` was refused without booting an isolate. Carries that failure as `cause`. The run that paid for the cold start got the failure itself, with `stage = 1`. Load-dependent cold-start failures (`ERR_WARMUP_LIMIT`, `ERR_MEMORY_LIMIT`) never break a prefix. Cleared by `DisposePrefix` for the member that sent it, or by a `Precompile` of the id with the same `hash` and heap lines, which rebuilds it as a fresh prefix for all its holders.                                                                   |
| `ERR_INSTANCE_RESET`                  | The run was an innocent victim: a co-resident run on the same shared instance was interrupted mid-execution (a CPU/memory/wall guard fired, a forced abort landed on running code, or it called dynamic `import()`, cause `unsupported`), so the instance could no longer be trusted and every run in flight on it failed. Carries `ResetInfo` (§5.6): the cause class and the culprit's wire run id (`0` when the instance retired while idle, with no run to blame, or when the culprit is a run of another member). Telemetry fields are this run's real partial values. Never retried automatically — the victim may have had side effects.                                                                                                                                                               |
| `ERR_PROTOCOL_DESYNC`                 | **Host-detected, never sent by the runtime.** The host read a `Result` whose `runId` is not the one it sent, a frame with no place in the run protocol, or bytes it cannot decode, so the two sides lost frame alignment. What became of a run already sent is unknown (`started` is `true`), telemetry is zero, and the connection is destroyed rather than reused. See §5.7.                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `ERR_CHILD_CRASHED`                   | **Host-detected, never sent by the runtime.** The host saw the runtime process exit before the run's `Result` arrived. A new process takes its place. Telemetry is zero; `started` says whether sandbox code ran (§5.13).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ERR_CHILD_UNREACHABLE`               | **Host-detected, never sent by the runtime.** The connection was lost before the run's `Result` arrived, or could not be opened, and the host did not see the process exit; that is not proof that it lives. Also when no process can be started. Either side may have closed the connection (§6). Telemetry is zero; `started` as above.                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ERR_CAPACITY_MEMORY`                 | The memory admission refused the run: it needed a NEW isolate and the runtime process's RSS plus the run's own hard line (band included) would cross the admission line (90% of container limit − host reserve) — or the run is uncapped (`memoryMb: 0`) while usage is at/above the budget. Nothing ran, telemetry is zero; retry when memory frees. Also refused: joining a warm instance that already serves runs while usage is at/above the budget. Reuse of an idle warm instance is never refused for memory. A runtime whose supervisor sent a `Grant` (§5.15) also refuses a new isolate that would cross the ceiling it set, or once its lease ran out; joining and reuse go on. The message names the limit: the admission line, the budget, the supervisor's memory ceiling, or the memory lease. |
| `ERR_CAPACITY_CPU`                    | The cores are full: the oldest waiting turn of the run's member has waited over 20 ms, the waiting cap (`--max-waiting`, 1,024 by default) of fresh runs already wait for their first turn on a core, or the member has its share of those places and the free ones are kept for the other connected members (DESIGN.md §6.4). The message says which. A fresh run (a one-off, a new instance, or a prefix run that joins or reuses one) is refused; replies, timers and aborts of admitted runs never are. A drained child (§5.12) refuses every fresh run with this code too. Refused before anything ran; telemetry is zero; retry when load falls (never helps on a drained child).                                                                                                                       |
| `ERR_QUEUE_FULL`                      | **Host-detected, never sent by the runtime.** The run was shed at the host's `maxQueuedRuns` bound — that many callers were already waiting for a run slot. Never reached the runtime; telemetry is zero.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `ERR_VERSION_MISMATCH`                | **Host-detected, never a run result.** The runtime answered `Authenticate` with `Hello` status `1`: it carries another package version (§5.1, §8). The host throws an `Error` with this `code` (name `Iso4HandshakeError`) from `createSandbox()`, naming both versions. Install `@iso4/sandbox` and `@iso4/v8-*` at the same version.                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `ERR_INTERNAL`                        | Runtime bug or unexpected host/runtime failure; also answers a call that reached a warm instance that had already ended, and a `Run` or `Precompile` whose key does not match the runtime's `--key` (§5.2).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |

---

## 8. Versioning

Two independent versions are checked at handshake time (§5.1), both fatal:

1. **The package version** — the `String` at the front of `Authenticate`
   and, behind the status, of `Hello`. It is the npm version of
   `@iso4/sandbox`, baked into the binary at build time; the two must be
   equal. `@iso4/sandbox` pins its `@iso4/v8-*` packages to the exact same
   version, and they are released together as a fixed group, so any wire
   change ships under a new version with no separate number to bump.
2. **The V8 serialization format version** — carried in each side's probe.
   Not ours to bump: V8 changes it, and neither Node nor rusty_v8 lets an
   embedder pin what it writes — the runtime instead relabels its emitted
   blobs' header to a Node-readable version (§5.1). The runtime accepts a
   host that writes a format it can read (`hostVersion <=
   runtimeReadVersion`), and the host proves the reverse direction by
   deserializing the runtime's probe.

`@iso4/sandbox` and every `@iso4/v8-*` package must be released together on
an incompatible protocol change — and, because the V8 format version rides
along with whichever V8 each side embeds, on any V8 bump too. That lockstep
release policy is what makes the hard-fail handshake acceptable: a mismatch
means the two halves were installed out of sync, which the error message says
outright.

---

## 9. The supervisor's control socket

`iso4-supervisor` (DESIGN.md §17) keeps the runtime process of one app and tells
the app's sandbox objects about it over a socket of its own, `ctl.sock` in the
pool directory. The directory is owner-only, and that is the access control, as
in §5.1.

**The start.** The host starts the program, which takes a directory or finds
that another one has it:

```txt
iso4-supervisor --binary <iso4-v8> --node-pid <pid of the host>
                --warm-budget-bytes <n> --host-reserve-bytes <n>
                --dir <pool directory> [--main-pid <pid> --main-start <n>]
                [--app <name>] [--by-descriptor]

iso4-supervisor --binary … --node-pid … --warm-budget-bytes … --host-reserve-bytes …
                --shared-in <temporary directory>
                (--script <process.argv[1]> [--connected] | --no-script | --thread)
                [--exec-arg <entry of process.execArgv>]…
                [--by-descriptor]
```

With `--dir` the host names an existing owner-only directory. The host's own
process is then the main process, whose end ends everything, unless `--main-pid`
and `--main-start` name another one, from an earlier `Welcome`. With
`--shared-in` the program works out the app that the host belongs to (DESIGN.md
§17) and creates or finds that app's directory. `--script` is for the main
thread, `--connected` says that its process has an open channel to a parent, and
every other thread passes `--thread`. Node starts with `--shared-in`. It uses
`--dir` for a private backend, after `unclear` for one, and to replace a supervisor
that died. A process that started an app's first supervisor from `--shared-in` is
not always its main process; `Welcome` names that.

`--app` names the app that a `--dir` belongs to; the program does not start in the
directory of another one. `--by-descriptor` says that the host reaches everything
in the directory through its own open descriptor. With `--dir` it then starts the
program in that directory, and the path is only a name for messages. With
`--shared-in`, and on Linux, the temporary directory may then be one where others
can replace entries. A host opens the directory that the start lines name without
following a link, and uses it only if it belongs to its user and nobody else has a
right on it.

It writes lines to stdout and closes it. The first is its package version, which
comes before the arguments are read, so a host of another version learns it too.
The second is the outcome. Further lines are a name, a space and a value; a host
ignores names it does not know.

| Outcome           | Further Lines              | Meaning                                                                                            |
| ----------------- | -------------------------- | -------------------------------------------------------------------------------------------------- |
| `ready`           | `dir <path>`, `app <name>` | This program has the directory, and `ctl.sock` takes connections.                                  |
| `running`         | `dir <path>`, `app <name>` | Another one has it. Its `ctl.sock` may not be there yet, or no more.                               |
| `other`           | `version <text>`           | A process of this other version still runs in it, and its supervisor is dead. Nothing was touched. |
| `unclear`         | `reason <text>`            | Only with `--shared-in`: nothing may be shared.                                                    |
| `error: <reason>` |                            | It did not start. The exit code is 1, otherwise 0.                                                 |

**Host → supervisor** carries one message, in the envelope of §1 and at most
8 KiB long: `Join` (`0x01`). It MUST arrive whole within 2 seconds of the
connect. A connection without that, or with anything else, is closed without an
answer.

| Field              | Encoding           | Notes                                                                                                 |
| ------------------ | ------------------ | ----------------------------------------------------------------------------------------------------- |
| `version`          | `String`           | The host's package version.                                                                           |
| `warmBudgetBytes`  | `Optional<u64>`    | This and the next two only if they were set explicitly.                                               |
| `hostReserveBytes` | `Optional<u64>`    |                                                                                                       |
| `binary`           | `Optional<String>` | The sandbox program; compared as a real path.                                                         |
| `osSandbox`        | `Optional<bool>`   | Whether the process must lock itself (DESIGN.md §1.2). A host on Linux always names it, others never. |
| `secret`           | `Optional<Bytes>`  | 16 bytes, from an earlier `Welcome`; used if the directory has none.                                  |
| `app`              | `Optional<String>` | The name from the start lines or `--app`. Any other one is refused, also none.                        |

The answer is `Welcome` or `Refused`, and `version` is the frozen front of all
three messages (§5.1): past it, another version's layout may differ.

After `Welcome` the connection is a membership. A host that is done closes its
writing side, and the supervisor closes the connection. For the last member it
first ends the process and removes the directory, so there the end of the stream
is the proof that nothing is left. A supervisor that follows a dead one may take up
to 500 ms for that, in which others can still join, and up to 10 s from its start
as long as the process reports runs in flight (§5.11): their hosts may not be back
yet. The end of the main process does the same for
all members. From the moment that this begins nobody is welcomed any more, and a
connection that still waits ends without an answer. A host whose connection ends
so, or that cannot connect after `running`, starts over with the program.

A stream also ends when the supervisor itself dies: then the process goes on, and
a new supervisor on the same directory takes it over. Every member starts one, with
`--dir`, `--app`, `--main-pid`, `--main-start` and the settings of its `Welcome`; one
gets `ready`, the others `running`, and all join. While a process of the old one is
left, the new one goes by the settings recorded in the directory, not by those it was
started with. If the directory has no whole secret or no whole record of the
settings, it ends that process before it writes `ready`, and starts a new one; without
the record, one with the OS sandbox on. If the process that is left is of another
version, the program writes `other` and changes nothing, and the host fails with
`ERR_VERSION_MISMATCH`: only a supervisor of that other version can go on with it. No
member starts a supervisor once the main process is gone.

If the new `Welcome` names another secret than the old one, the host uses no
connection from before any more. A `Ready` for a process that it has connected to
with the old secret does not count: the host kills that process, and waits for
the next one.

**Supervisor → host:**

| Byte   | Message       | When                                                                                                                                              |
| ------ | ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `0x01` | `Ready`       | A process takes connections, or a new supervisor has taken it over.                                                                               |
| `0x02` | `Gone`        | A process is gone: collected, or its pid with its start time does not exist. Also if one could not be started; its `id` then never had a process. |
| `0x03` | `Unavailable` | None can be started right now; the supervisor goes on trying.                                                                                     |
| `0x04` | `Welcome`     | First, and once: the host is a member.                                                                                                            |
| `0x05` | `Refused`     | First and last: the host is none.                                                                                                                 |

`Welcome`:

| Field              | Encoding | Notes                                                                                              |
| ------------------ | -------- | -------------------------------------------------------------------------------------------------- |
| `version`          | `String` | The supervisor's package version.                                                                  |
| `warmBudgetBytes`  | `u64`    | This and the next two are the values that count for all members.                                   |
| `hostReserveBytes` | `u64`    |                                                                                                    |
| `binary`           | `String` | The real path, resolved once at the first start.                                                   |
| `mainPid`          | `u32`    | The app's main process.                                                                            |
| `mainStart`        | `u64`    | Its start time, as `--main-start` takes it.                                                        |
| `secret`           | `Bytes`  | 16 random bytes, the descriptor token (§5.1) of all members. Kept when the supervisor is replaced. |

`Refused`:

| Field     | Encoding | Notes                                                                                                          |
| --------- | -------- | -------------------------------------------------------------------------------------------------------------- |
| `version` | `String` | The supervisor's package version.                                                                              |
| `setting` | `u8`     | What differs: `0 = version`, `1 = warm budget`, `2 = host reserve`, `3 = binary`, `4 = app`, `5 = OS sandbox`. |
| `running` | `String` | The value that counts, a number in decimal, for the OS sandbox `on` or `off`.                                  |

A host of another version that meets a supervisor which never had a member ends it
by asking: that host has just started it.

After `Welcome` a member gets the last `Gone`, if there was one, and what followed
it. If a process is ready, a `Gone` without `wasReady` and an `Unavailable` from
before it are left out: they tell of tries that are over. The supervisor starts the next process by itself after every `Gone`, and only
once the old one is gone. So a message that names a later id also says that every
earlier process is gone.

`Ready`:

| Field    | Encoding | Notes                                                                        |
| -------- | -------- | ---------------------------------------------------------------------------- |
| `id`     | `u64`    | The process's `--id`, as in its `Hello`. Never reused in the pool directory. |
| `pid`    | `u32`    | For people and tests.                                                        |
| `socket` | `String` | Where to connect to (§5.1), below the pool directory.                        |

A host MUST NOT follow a `socket` that is absolute or has an empty, `.` or `..`
part.

`Gone`:

| Field           | Encoding | Notes                                                                                  |
| --------------- | -------- | -------------------------------------------------------------------------------------- |
| `id`            | `u64`    |                                                                                        |
| `wasReady`      | `bool`   | This supervisor reported it `Ready` before.                                            |
| `otherVersion`  | `bool`   | The program is of another version than the supervisor.                                 |
| `noMemory`      | `bool`   | The system or the container has no memory left to start it.                            |
| `containerFull` | `bool`   | The supervisor ended it: the container was nearly out of memory, and it held the most. |
| `exitKind`      | `u8`     | `0 = unknown`, `1 = exit code`, `2 = signal`. Unknown if the supervisor ended it.      |
| `exitValue`     | `u32`    | The code or the signal, else 0.                                                        |
| `retryMs`       | `u32`    | How long the next start waits.                                                         |
| `text`          | `String` | The reason, for people.                                                                |

`Unavailable`:

| Field      | Encoding | Notes                                                             |
| ---------- | -------- | ----------------------------------------------------------------- |
| `noMemory` | `bool`   | The container has no free memory for a process, or none is known. |
| `text`     | `String` | The reason, for people.                                           |

It is sent once while the reason stays the same.
