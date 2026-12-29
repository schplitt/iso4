# Native side of iso4

The Rust code behind `@iso4/sandbox`. It builds one binary, `iso4-v8`, which
the TypeScript package spawns and talks to over a Unix socket. The binary is
shipped inside the `@iso4/v8-<platform>` npm packages and is never published
to crates.io.

## The five crates

| Crate                 | What It Is                                                                                                                                                | Depends On              |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------- |
| [`types/`](./types)   | The plain Rust types every side agrees on: limits, the shape of a prefix, bridge records, error payloads. No V8, no sockets.                              | nothing                 |
| [`wire/`](./wire)     | The child's frame codec: the envelope, the message types, the handshake and the payloads that need no V8. No V8, no sockets.                              | `types`                 |
| [`core/`](./core)     | The engine. Isolates, limits, warm instances, the prefix store, the web globals, the value codec, the startup snapshot. It never sees a byte of the wire. | `types`                 |
| [`server/`](./server) | The binary. Opens the socket, speaks the frame protocol in `docs/protocol.md` through `wire`, and drives the engine.                                      | `core`, `wire`, `types` |
| [`pool/`](./pool)     | The pool supervisor's logic (`DESIGN.md` §17): its children and their records on disk. Never links V8.                                                    | nothing                 |

Why the split: the engine and the wire change for different reasons. A new
frontend (a standalone service, a different transport) links `core` and
never touches `server`. The pool supervisor runs no V8, so `pool` links
neither. See `DESIGN.md` §8.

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
pnpm test:native         # cargo test for all five crates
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

The binary logs to stderr, which `@iso4/sandbox` forwards. `ISO4_LOG`
(`error`, `warn`, `info`, `debug`, `trace`; default `info`) in the
environment the host spawns the binary from sets the level;
`ISO4_V8_TRACE=1` still means `trace` when `ISO4_LOG` is unset, empty or
not a level name; a set `ISO4_LOG` level wins. Lines are `[iso4-v8] <message>`
plus logfmt `key=value` pairs: one `run` line per run at `debug`, one
`connection` line when a connection ends, and prefix lines (`prefix
stored` and `prefix disposed` at `info`, `prefix broken` at `warn`;
DESIGN.md §1.2).

Code logs with the `log` crate's macros (`log::warn!`, `log::debug!(k = v;
"msg")`); `server/src/main.rs` installs core's logger (`core/src/log.rs`)
first thing. A line stderr cannot take is dropped or cut short, never a
panic: `eprintln!` panics on a failed write, and a release build aborts on
panic, so a closed stderr pipe would end the process and every run in it.
The fatal line, in `server/src/crash.rs`, has its own allocation-free write.

## License

MIT
