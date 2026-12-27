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

## Building V8 from source

The `v8` crate can also link a library you built yourself.
`scripts/build-v8.sh` clones [rusty_v8](https://github.com/denoland/rusty_v8)
at the version `scripts/prepare-v8.ts` pins and builds it with the settings of
its own releases. Plan for about 20 GB of free disk and an hour or more.

**1. Install the tools.** On Ubuntu 22.04:

```sh
sudo apt-get update
sudo apt-get install -y build-essential curl git libglib2.0-dev pkg-config python3 xz-utils
```

Use 22.04 even if you have something newer: the x64 build compiles against the
machine's own glibc headers, and newer ones can raise the oldest Linux the
library runs on. For arm64 Linux, also build on an x64 machine, and install the
cross compiler there too:

```sh
sudo apt-get install -y g++-10-aarch64-linux-gnu
```

On macOS you need Xcode and `python3` instead.

On all of them, install Rust with [rustup](https://rustup.rs).

**2. Get clang 21.** The bindings generator needs its libclang. Pick
the line for the machine you are on, not for the target:

- Linux x64: `llvm=LLVM-21.1.8-Linux-X64`
- Linux arm64 (only for step 4): `llvm=LLVM-21.1.8-Linux-ARM64`
- macOS: `llvm=LLVM-21.1.8-macOS-ARM64`

Then, in the same shell:

```sh
curl -fLO https://github.com/llvm/llvm-project/releases/download/llvmorg-21.1.8/$llvm.tar.xz
tar -xJf $llvm.tar.xz
export LIBCLANG_PATH=$PWD/$llvm/lib
```

**3. Build.** From the root of this repository, with a work directory that is
outside it and not in use yet. First the line for your target:

- Linux x64: `target=x86_64-unknown-linux-gnu`
- Linux arm64: `target=aarch64-unknown-linux-gnu`
- macOS: `target=aarch64-apple-darwin`

```sh
bash scripts/build-v8.sh $target ~/v8-build
```

The library, the bindings and the list of V8 build settings are then in
`~/v8-build/out`.

**4. Build iso4 with it**, on a machine of the target platform. This needs
Node and pnpm in the versions the root `package.json` names.

For Linux x64 and macOS, stay in the same shell. For Linux arm64, first copy
the output to the arm64 machine (put in its host name):

```sh
ssh arm64-machine mkdir -p v8-build
scp -r ~/v8-build/out arm64-machine:v8-build/
```

There, check out the same commit of this repository and do steps 1 and 2
without the cross compiler. Stay in that shell and set the target:

```sh
target=aarch64-unknown-linux-gnu
```

On Linux, x64 and arm64, iso4 also needs a recent `clang++` on `PATH`. The
clang from step 2 has one. Skip this on macOS, where the build uses Apple's
clang:

```sh
export PATH=$LIBCLANG_PATH/../bin:$PATH
export CXX=clang++
```

Ubuntu 22.04 also needs newer C++ headers than its default ones:

```sh
sudo apt-get install -y libstdc++-12-dev
```

Then, on every platform, from the root of this repository:

```sh
export RUSTY_V8_ARCHIVE=~/v8-build/out/librusty_v8_release_$target.a.gz
export RUSTY_V8_SRC_BINDING_PATH=~/v8-build/out/src_binding_release_$target.rs
pnpm install
pnpm build
```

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
