# iso4-wire

The child's frame codec, without V8 or sockets: bytes in, bytes out.

## What is in it

`frame` holds the envelope (4-byte big-endian length, 1-byte type,
payload), both message-type tables, the `Authenticate` and `Hello`
payloads, the parsers for what the host sends (except `BridgeResponse`) and
the stream encoders. The layouts are documented in `docs/protocol.md`.

`pieces` holds what a large run message in pieces needs: the header of a
piece and the receiver that checks and joins them (`docs/protocol.md` §5.14).

V8-serialized values stay opaque bytes here. The encoders that take engine
types (run results, stats, prefix lists), the bridge call header and the
`BridgeResponse` parser live in `crates/server/src/wire.rs`.

## Who uses it

`iso4-server` reads every frame through it and takes the message types and
the frame ceiling from it; its outbox writes the outbound envelope itself.
