# Native side of iso4

The Rust code behind `@iso4/sandbox`. It builds one binary, `iso4-v8`, which
the TypeScript package spawns and talks to over a Unix socket. The binary is
shipped inside the `@iso4/v8-<platform>` npm packages and is never published
to crates.io.

## The seven crates

| Crate                   | What It Is                                                                                                                                                | Depends On              |
| ----------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------- |
| [`types/`](./types)     | The plain Rust types every side agrees on: limits, the shape of a prefix, bridge records, error payloads. No V8, no sockets.                              | nothing                 |
| [`wire/`](./wire)       | The child's frame codec: the envelope, the message types, the handshake and the payloads that need no V8. No V8, no sockets.                              | `types`                 |
| [`core/`](./core)       | The engine. Isolates, limits, warm instances, the prefix store, the web globals, the value codec, the startup snapshot. It never sees a byte of the wire. | `types`                 |
| [`server/`](./server)   | The binary. Opens the socket, speaks the frame protocol in `docs/protocol.md` through `wire`, and drives the engine.                                      | `core`, `wire`, `types` |
| [`pool/`](./pool)       | The pool supervisor's logic (`DESIGN.md` §17): its children and their records on disk. Never links V8.                                                    | nothing                 |
| [`storage/`](./storage) | The files of databases (`DESIGN.md` §18): pages, owner numbers, deletion, the check of every save. No SQLite.                                             | nothing                 |
| [`sqlite/`](./sqlite)   | SQLite, reading and saving its pages through `storage`. Opens no file.                                                                                    | `storage`               |

Why the split: the engine and the wire change for different reasons. A new
frontend (a standalone service, a different transport) links `core` and
never touches `server`. The pool supervisor runs no V8, so `pool` links
neither. `storage` and `sqlite` are not part of the binary yet. See
`DESIGN.md` §8.

## Also here

- `vendor/v8/` (gitignored) is the pinned `v8` crate with `patches/`
  applied. `scripts/prepare-v8.ts` unpacks it; the workspace `Cargo.toml`
  points `[patch.crates-io]` at it. Bump the version in that script.
- `rust-toolchain.toml` pins Rust stable.
- `Cargo.toml` is the workspace root. Profiles and the `v8` patch live there,
  not in the member crates.

## Build and test

Always from the repo root, so the scripts can prepare `vendor/` first:

```sh
pnpm build:native:dev    # debug binary, copied into the platform package
pnpm build:native        # release binary
pnpm test:native         # cargo test for all seven crates
pnpm check:native        # cargo check --all-targets
pnpm lint:native         # clippy with warnings denied
pnpm fmt:native          # rustfmt
pnpm bench:native        # criterion micro benches (core)
```

Plain `cargo` works too once `pnpm prepare:v8` has run:

```sh
cargo build --manifest-path crates/Cargo.toml --package iso4-server
```

Such a binary carries version `0.0.0-dev`, which `@iso4/sandbox` refuses.
For one Node connects to, use `pnpm build:native:dev` or set `ISO4_VERSION`.

The first build downloads a prebuilt `librusty_v8.a` (about 100 MB). On
Linux, `core/build.rs` needs `clang++` to compile `clock_platform.cc` and
`oom_handler.cc` against the vendored V8 headers.

## Diagnostics

The binary logs to stderr, which `@iso4/sandbox` forwards. Handshake
failures, protocol violations, and prefix lifecycle events are always
logged. Per-run trace lines are off by default because they cost 2 to 4 %
on a hot `prefix.call()`; turn them on with `ISO4_V8_TRACE=1` in the
environment the host spawns the binary from.

A log line that stderr cannot take is dropped or cut short. Every log line goes through
`iso4_core::log!` (the fatal line, in `server/src/crash.rs`, has its own allocation-free write),
never `eprintln!`: that one panics on a failed write, and
a release build aborts on panic, so a closed stderr pipe would end the
process and every run in it.

## License

MIT
