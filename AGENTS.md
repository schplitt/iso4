# AGENTS.md

## Project Overview

**iso4** is a fast, sandboxed V8 isolate runtime with permission-controlled
`fetch` and pluggable modules. Built primarily for the prepare-once,
call-many pattern: host code prepares a prefix (globals, data, tool bindings,
and the code that uses them) once, then calls its exports many times with
`prefix.call()`; throwaway code runs once with `sandbox.run()`. The prefix is stored as
source (`prepare()` evaluates nothing, DESIGN.md §16.4) and evaluated per
isolate — there is no runtime V8 snapshot
(DESIGN.md §11.6); every isolate boots from one build-time snapshot of the
runtime surface (§11.7) — and prefix runs are served by resident warm
instances that skip that evaluation on reuse (DESIGN.md §13.2.1).

The project is a pnpm monorepo. Architecture and rationale are documented
exhaustively in four files:

- **`DESIGN.md`** — architecture, execution model, limits, security model,
  phased build plan. The design contract. Read this first for any non-trivial
  change, and before adding code to a new package or moving code between
  packages.
- **`docs/protocol.md`** — the canonical wire reference: frame table, payload
  layouts, error codes, versioning. Authoritative for anything on the socket.
- **`docs/conformance.md`** — what the sandbox actually exposes, per API, with
  support markers and known deviations. Measured against the shipped runtime,
  so it wins over DESIGN.md on questions of fact. Update it in the same commit
  as any change to the guest-visible surface.
- **`packages/iso4-sandbox/src/types.ts`** — canonical public API surface for
  `@iso4/sandbox`. Changes here are API changes and must align with DESIGN.md.

## Architecture

```
iso4/                              ← workspace root
  DESIGN.md                        ← design contract
  docs/protocol.md                 ← wire protocol reference
  package.json                     ← workspace root (private)
  pnpm-workspace.yaml              ← packages glob + catalog
  eslint.config.js                 ← @schplitt/eslint-config
  tsconfig.tests.json              ← types for the lint rule that finds forgotten promises in tests; only eslint reads it
  scripts/build-native.ts          ← cargo build + copy binary into the platform package
  scripts/repeat-tests.ts          ← CI: runs the test files a PR adds or changes 20 times, red when one fails or not every round ended; its head names what it misses
  scripts/repeat-reporter.ts       ← its Vitest reporter
  scripts/repeat-runner.ts         ← its Vitest runner: fails a test that failed in an earlier try or before it skipped itself; its head names what stays unseen
  scripts/mutation-rust.ts         ← CI report: changes in a PR's Rust lines (wire, pool, core, server, sqlite, storage, storage-link, storage-server) that no test notices; several jobs, joined into one summary
  scripts/mutation-typescript.ts   ← the same for the TypeScript lines (iso4-fetch, iso4-sandbox)
  scripts/mutation-tools/          ← its tools: an install and lockfile of their own, outside the workspace
  scripts/visible.ts               ← writes and checks the `__snapshots__/visible.txt` of each package
  .github/workflows/               ← CI + release
  packages/
    iso4-sandbox/                  ← @iso4/sandbox (the runtime)
      src/
        index.ts                   ← public re-exports + createSandbox
        types.ts                   ← canonical API types
        client.ts, pool.ts, ipc.ts ← IPC client, connection pool, frame codec
        utils.ts                   ← @iso4/sandbox/utils entry; re-exports names.ts
        names.ts                   ← name rules; imports nothing (no client/binary)
      tests/
      bench/
      __snapshots__/tsnapi/        ← public API snapshot (tsdown --update-snapshot)
      package.json
      tsconfig.json                ← standalone (no extends), copied from starter template
      tsdown.config.ts
    iso4-fetch/                    ← @iso4/fetch
    iso4-v8-<platform>/            ← native Rust binaries (built in CI, not committed)
  crates/                          ← Rust workspace (Cargo.toml, rust-toolchain.toml)
    Cargo.toml                     ← members + [profile.release] + [patch.crates-io] v8
    vendor/v8/                     ← gitignored, unpacked by scripts/prepare-v8.ts
    patches/                       ← patches applied to the vendored v8 crate
    types/                         ← iso4-types (lib): plain shared types, no V8, no sockets
      src/lib.rs                   ← limits, prefix shape, calls, bridge records, error payloads
    core/                          ← iso4-core (lib): the engine
      build.rs                     ← builds the startup snapshot (compiles the core modules in) + the .cc files
      benches/micro.rs             ← criterion micro suite
      tests/wpt/                   ← vendored WPT URL corpus
      src/
        lib.rs                     ← the export list
        native.rs                  ← SNAPSHOT_BLOB, new_platform, the OOM handler registration
        engine.rs                  ← Engine: prefix store + warm registry; prepare/run/prefix_run, RunHandle
        prefix.rs                  ← stored prefix shape, rebind validation
        v8/                        ← the engine core
          mod.rs                   ← module list and re-exports only; outside code imports `crate::v8::X`, submodules private
          runloop.rs               ← run entry points, run I/O, the turn loop, output assembly
          cores.rs                 ← the core loops: one thread per core, the shared ready queue, parking and waking one-off runs and warm instances
          instance.rs              ← a warm instance's turns on the core loops: queue, deadlines, completions, taint sweep
          isolate.rs               ← isolate creation: platform, limits, budgets, warm InstanceCore
          runtable.rs              ← per-run state table, run tokens, attribution, the load meter, the CPED rider
          exceptions.rs            ← thrown V8 values to RunError: capped text, syntax errors, error fields
          oom_label.rs             ← the fatal hook: the per-isolate OomRecord and the OOM and V8 fatal callbacks
          console.rs               ← console.* capture: wrapped methods, rendering, per-run buffers
          timers.rs                ← setTimeout/clearTimeout natives and the timer turn
          visible.rs               ← test: `src/visible-values.txt` equals the limits in the code
          guard.rs                 ← limit guard: per-turn CPU/wall deadlines on one watchdog thread
          globals.rs               ← host globals installed natively, reserved names, waitUntil + PendingWork, iso4:runtime
          modules.rs               ← prefix evaluation, module resolver, native host modules, export extraction
          bridge.rs                ← bridge globals and trampolines, stubs, bridge errors, host → sandbox calls
          streams.rs               ← streamed bodies both ways: hydration, credit, pulls, delivery
          node/                    ← the node:* modules the sandbox mirrors, one file per specifier
            async_hooks.rs         ← node:async_hooks: AsyncLocalStorage over V8's CPED slot
          testsupport.rs           ← test-only run shorthands + the in-memory host end of a link
        warm.rs                    ← warm-instance registry
        link.rs                    ← HostLink/Observer traits, Outbound/Inbound messages (the engine's only way out)
        log.rs                     ← `log!`: one stderr line per write, never panics
        snapshot.rs                ← build-time startup snapshot: create, boot, external refs
        clock_platform.cc          ← V8 platform whose wall clock is the isolate's frozen clock
        oom_handler.cc             ← binds V8's data-carrying OOM handler + the process-wide OOM callback
        code_install.cc            ← re-requests V8's background code install after a top-level lock (build.rs checks V8's source)
        policy.rs, rss.rs          ← eviction/pressure decisions + RSS reader
        types.rs, errors.rs        ← re-export of iso4-types; RunError, FailureOutput, codes/names/messages
        blob.rs, webcodec.rs       ← V8 serialization, host-type descriptors
        webtypes.rs, webtypes.js   ← web globals installed into the snapshot
    server/                        ← iso4-server (bin iso4-v8): the socket frontend for Node
      src/
        main.rs                    ← arg parsing, UDS accept loop
        process.rs                 ← the --node-pid watch
        crash.rs                   ← the crash file, the fatal line, the signal handlers
        oom.rs                     ← oom_score_adj at startup (Linux), so the kernel kills the child before Node
        hardening.rs               ← Linux OS sandbox: Landlock, seccomp, no core dumps
        session.rs                 ← per-connection frame glue: handshake, demux, the connection's HostLink
        outbox.rs                  ← the connection's outbound frame queue and writer thread
        wire.rs                    ← encoders for what the engine sends back (results, stats, prefix lists)
    wire/                          ← iso4-wire (lib, no V8, no sockets): the child's frame codec
      src/
        frame.rs                   ← envelope, message types, handshake, the payloads that need no V8
    pool/                          ← iso4-pool (lib, no V8): the pool supervisor's logic
      src/
        lib.rs                     ← the export list
        decider.rs                 ← the pod memory decider, sans IO: stats in; grants, sheds, spawn freeze out
        layout.rs                  ← the pool directory: incarnation file, one `<inc>.<n>/` per child (sock, crash)
    storage/                       ← iso4-storage (lib, no SQLite, no V8): the files of databases, the check of every save
      src/
        lib.rs                     ← the export list; what is on disk and what a failed write means
        storage.rs                 ← Storage (create, claim, open, delete a store) and Session (read a page, save)
        save.rs                    ← a save that arrives in pieces: what is in memory, whose turn it is, when it counts
        store.rs                   ← one store's files and the order they are written in, repair at opening
        format.rs                  ← the bytes of the owner file, the heads, the log's slots and records
        disk.rs                    ← every change on disk goes through here
        faults.rs                  ← feature `faults`, tests only: a hook that sees those changes and fails them
        id.rs, error.rs            ← random worker and store ids; Error, Refusal
    storage-link/                  ← iso4-storage-link (lib, no V8): the messages of the storage program and the side that asks
      src/
        message.rs                 ← every message, bytes in, bytes out
        endpoint.rs                ← the sandbox process: takes connections, opens stores, RemoteSession
        control.rs                 ← whoever starts sandbox processes: create, claim, delete, attach
        process.rs, time.rs        ← a process start (number and start time); sending and receiving up to a point in time
    storage-server/                ← iso4-storage-server (lib + bin, no V8, no SQLite): the storage program
      src/
        main.rs                    ← arguments, the limit of open files
        lib.rs                     ← Server: the control socket, the attached processes, Limits
        process.rs                 ← one attached process: connects to it, checks who listens there, its places
        connection.rs              ← one open store: its requests, a save piece by piece
      tests/                       ← the cases of iso4-storage and iso4-sqlite with two processes, and border.rs
      benches/border.rs            ← what the border costs, what a busy process costs another
    sqlite/                        ← iso4-sqlite (lib, no V8): SQLite on a storage session
      src/
        lib.rs                     ← Database: opens SQLite on a session; what SQL may not reach
        setup.rs                   ← set_up: SQLite's settings and start, once per process
        vfs.rs                     ← SQLite's file layer: reads pages from the session, saves at a commit (DESIGN.md §18.4)
```

### `crates/`

Nine crates. `server` → `core` → `types`; `server` → `wire` → `types`;
`storage-server` → `storage-link` → `storage`; `sqlite` → `storage`; `pool`
stands apart. Only `core` and `server` link V8. Nothing uses the database
crates yet, except tests.

- **`iso4-core`** owns isolates, limits, the turn loop, the warm registry,
  the prefix store, web globals, console, the value codec, the memory meter,
  the policy functions and the startup snapshot. It encodes no frame and
  owns no socket: it answers through the `HostLink` trait in
  `link.rs`, and frontends decide who answers a bridge call.
- **`iso4-types`** owns the plain shared types: limits, prefix spec, bridge
  targets, error payloads. No V8, no sockets. `core/src/types.rs` re-exports
  it.
- **`iso4-wire`** owns the child's frame bytes: the envelope, the message
  types, the handshake payloads and every payload that needs no V8. No V8,
  no sockets: bytes in, bytes out. The encoders that take engine types stay
  in `server/src/wire.rs`.
- **`iso4-server`** owns the Unix socket, the frame protocol in
  `docs/protocol.md` (through `iso4-wire`), the handshake, the
  per-connection demux and writer. It has no lib target.
- **`iso4-pool`** owns the pool supervisor's logic (DESIGN §17): its
  children and their records on disk. It never links V8, so it never
  depends on `core`.
- **`iso4-storage`** owns the files of databases (DESIGN §18): their format,
  the order of writes and flushes, owner numbers, deletion, and the check of
  every save. It knows pages, not SQL. Every change on disk goes through
  `disk.rs`, so the tests can fail and record it.
- **`iso4-storage-link`** owns the messages of the storage program (DESIGN
  §18.5), the sandbox process's side of them, and the control side. It opens no
  database files. On Linux it reads `/proc/<pid>/stat` for the process start
  time. A test case of `storage` or `sqlite` lies in `tests/cases/` and runs
  twice: there in one process, in `storage-server` with two.
- **`iso4-storage-server`** owns the storage program: which process may use
  which workers, and what one process can cost the others. A sandbox process
  can send it anything, so it must not panic (a release build aborts, for
  everybody) nor wait for a process while it holds something shared.
- **`iso4-sqlite`** owns SQLite and its file layer. It opens no database,
  journal or temporary file itself: pages come from an `iso4_storage::OpenStore`.
  `set_up` makes SQLite ready once per process and is `unsafe`: its safety
  comment says what the process has to promise. The raw connection is behind the
  feature `connection`, meant for tests.

### `packages/iso4-sandbox`

The two-process dynamic runtime package (`@iso4/sandbox`). Owns:

- Public API: `createSandbox`, `Runtime`, `PrecompiledPrefix`, the type
  system declared in `src/types.ts`.
- IPC client + binary frame codec talking to the Rust V8 process.
- Bridge dispatch routing `_hostCall` frames to host-supplied handlers for
  configured globals/functions and imports.
- Mechanical fetch hygiene when the host chooses to expose `fetch`:
  header/URL/method validation, body size cap, no-auto-redirect default.
  Anything that is not policy.
- Runtime-owned sandbox shims where explicitly designed. `console.*` capture
  is one of them and it ships as native V8 callbacks in `v8/console.rs`
  (`install_console`), buffered per call and returned with the run's result —
  never an inline JS prelude.

Does **not** own:

- Any HTTP client. `fetch` is not special-cased as an always-present runtime
  global; hosts expose it through the bridge when needed.
- Any policy. Allow/deny decisions live in handlers the host supplies.
- Any Node-stdlib emulation. Those live in sibling `@iso4/<name>` packages.

### Sibling packages

`@iso4/fetch` (shipped) and the planned `@iso4/fs`, `@iso4/crypto`, … are
tiny factory packages that produce `FetchHandler` or host-import values ready
to plug into `createSandbox({ globals, imports })`. They hold policy and
capability surface; `@iso4/sandbox` holds none. A new one is added by the
same rule: it may depend on `@iso4/sandbox`'s public types only, never on its
internals.

## Development

```sh
pnpm install           # bootstrap workspace
pnpm build:dev         # build native binary (debug) + all TS packages — use for local dev
pnpm build             # build native binary (release) + all TS packages — use for CI / release
pnpm test:run          # cargo test (Rust unit tests) + `pnpm visible check` + vitest once across all TS packages
pnpm test              # vitest in watch mode (developer use only, TS only)
pnpm lint              # eslint
pnpm lint:fix          # eslint --fix
pnpm typecheck         # tsc --noEmit across packages
pnpm changeset         # record a per-package version bump (use on every user-facing change)
pnpm build:native      # build + copy release binary only (no TS build)
pnpm build:native:dev  # build + copy debug binary only (no TS build)
pnpm visible           # list again what users can notice, in packages/*/__snapshots__/visible.txt
pnpm test:native       # cargo test only (Rust unit tests, no TS)
pnpm lint:native       # cargo clippy, all targets, warnings are errors
pnpm fmt:native        # cargo fmt
pnpm fmt:native:check  # cargo fmt --check
pnpm deny:native       # cargo deny: advisories, licenses, sources, bans (needs cargo-deny)
```

**Important:** The TS integration tests (`integration.test.ts`, `e2e.test.ts`) spawn
the native binary from the platform package (`packages/iso4-v8-<platform>/bin/iso4-v8`).
That binary must be built and copied before running TS tests. `pnpm build:dev` (or
`pnpm build`) does this. Running `pnpm test:run` without building first will use
whatever binary was last installed/built.

**Test baseline:** `pnpm test:run` should report **0 failures**. Run it for the
live pass/skip counts — don't rely on a number recorded here, it goes stale as
PRs land. The remaining skips cover features not yet implemented and are tracked
against the phase roadmap in `DESIGN.md`. Any new failure is a regression; the
skipped count should only drop as later phases land.

Toolchain:

- **pnpm** for package management (catalog + workspace protocol).
- **TypeScript** with strict config. Each package has its own standalone
  `tsconfig.json` copied from the starter template — no `extends`, no
  project references. Cross-package type resolution happens via pnpm's
  workspace symlinks in `node_modules`, not via TS project references.
- **tsdown** for builds; packages emit ESM only.
- **vitest** for tests, per package.
- **eslint** via `@schplitt/eslint-config`.
- **@changesets/cli** for per-package versioning + changelogs. See
  `.changeset/README.md` for the workflow.
- **mise** pins the Node version (`mise.toml`).
- **cargo** (Rust stable) for the workspace under `crates/`. Every `pnpm
  *:native` script passes `--manifest-path crates/Cargo.toml`; the binary is
  built with `--package iso4-server`. `crates/core/build.rs` also compiles
  its `src/*.cc` files against the vendored V8
  headers and Chromium's libc++; on Linux that needs `clang++` (g++ cannot
  compile those headers). V8 calls missing from rusty_v8 go in core's C++
  when the prebuilt `librusty_v8.a` already exports them: rusty_v8's own
  `binding.cc` ships inside that archive, so a patch to it would not link.
- **clippy** and **rustfmt** for Rust. The lint set lives in
  `[workspace.lints]` in `crates/Cargo.toml` (every crate inherits it) and in
  `crates/clippy.toml`; CI fails on any clippy warning and on any rustfmt diff.

## Code Style

- ESM only (`"type": "module"` everywhere).
- TypeScript strict mode enabled, plus extras: `exactOptionalPropertyTypes`,
  `noUncheckedIndexedAccess`, `noPropertyAccessFromIndexSignature: false`,
  `isolatedDeclarations`, `verbatimModuleSyntax`.
- Build via `tsdown` (zero-config-ish).
- Lint via `@schplitt/eslint-config` (the eslint.config.js is one-line).

## Testing

- Tests live in `packages/<pkg>/tests/`, named `*.test.ts`.
- Use `pnpm test:run` (single shot, no watch) in any automated path.
- Use `pnpm test` only for interactive development.
- Import from `../src` (relative) inside a package's tests.
- Cross-package integration tests (runtime ↔ Rust binary) will live in a
  top-level `bench/` or `examples/` once the runtime is wired up; not
  required during the scaffolding phase.

## Maintaining Documentation

When making changes to the project:

- **`DESIGN.md`** — Update whenever architecture, the execution model,
  resource-limit semantics, the security model, or the API surface changes.
  This is the design contract. Out-of-date design docs cost more than the
  code they describe. Also update it when a package is added, dependency
  direction shifts, or versioning policy changes.
- **`docs/protocol.md`** — Update whenever a frame, payload field, error
  code, or handshake rule changes. It is authoritative for the wire; where it
  and `DESIGN.md` disagree about frames, `DESIGN.md` is the one that is stale.
- **`packages/iso4-sandbox/src/types.ts`** — Update whenever the `@iso4/sandbox`
  API changes. Any deviation between this and `DESIGN.md` is a bug. JSDoc
  here is the published API documentation, so it must not describe removed
  behavior; changing it updates `__snapshots__/tsnapi/` (run
  `npx tsdown --update-snapshot` in the package and commit the result).
- **`packages/<pkg>/__snapshots__/visible.txt`** — What users can notice besides
  the types: error codes, limits, option defaults, environment variables, names
  in the sandbox, supported systems. Never edit it: run `pnpm visible` after such
  a change and after a rebase (on a conflict take either side first), and commit
  the result. `pnpm visible check`, part of `pnpm test:run`, fails on an old list.
  Names come from the code. Values it cannot read there stand in the
  `visible-values.txt` next to the code, and a test compares them with the code:
  a new option, a new sandbox module or a new fixed limit needs a row there.
  In CI the job "Changes users can notice" remarks in its summary when a list or
  the types changed without a changeset; it stays green.
- **`AGENTS.md`** (this file) — Update with technical details, architecture,
  and best practices for AI agents.
- **`README.md`** — Update with user-facing documentation for end users:
  - ✅ New exported utilities or functions from any package.
  - ✅ New configuration options.
  - ✅ Changes to existing API behavior.
  - ✅ Installation or setup instructions.
  - ✅ Usage examples that should appear on first read.
- **Per-package `README.md`** — Update when that package's specific API or
  setup changes. The root README is for project orientation; per-package
  READMEs are for users of that package specifically.

## Agent Guidelines

When working on this project:

1. **Read the design docs first.** Almost every non-trivial change touches
   a decision already recorded in `DESIGN.md` or `docs/protocol.md`; reading
   the relevant section is cheaper than re-deriving it.
2. **Keep `types.ts` and `DESIGN.md` in sync.** If you change the API, both
   files change in the same commit. If you cannot match them, ask before
   committing.
3. **Run tests** after making changes: `pnpm test:run` (single-shot).
4. **Run linting**: `pnpm lint` (or `pnpm lint:fix`); when Rust changed,
   also `pnpm lint:native` and `pnpm fmt:native:check`.
5. **Run type checking** before committing: `pnpm typecheck`.
6. **Validation order**: `pnpm lint:fix` → `pnpm fmt:native` → `pnpm lint:native` → `pnpm typecheck` → `pnpm build:native:dev` → `pnpm test:run`. The native build step is required so the TS integration tests use the current binary. Skip the native steps only when the Rust source has not changed.
7. **Public API stays in `packages/<pkg>/src/index.ts`.** All re-exports
   listed explicitly. No barrel-exports of `*`. A subpath entry
   (`@iso4/sandbox/utils` → `src/utils.ts`) follows the same rule and has
   its own tsnapi snapshot.
8. **Add tests** for new functionality in `packages/<pkg>/tests/`.
9. **Record learnings** — When the user corrects a mistake or provides
   context about how something should be done, add it to the "Project
   Context & Learnings" section below if it's a recurring pattern (not a
   one-time fix).
10. **Notify documentation changes** — When updating `README.md`,
    call out the changes to the user at the end of your response so they
    can review and don't overlook them.
11. **Keep protocol docs in sync with code** — Whenever a new `RunError`
    variant or `ERR_*` code is added, all four of the following must be
    updated in the same commit:
    - `RunError` enum and `RunError::code`/`name`/`message` in `errors.rs`
    - `RunErrorCode` union in `packages/iso4-sandbox/src/types.ts`
    - Error-code table in `docs/protocol.md` §7
    - Any relevant limits/semantics prose in `DESIGN.md` §4.1 (for limit
      fields) or the appropriate design section (for new concepts)
      Missing any of these is a documentation bug equivalent to a broken
      API contract.
12. **Use available workflow tools first** — When the user asks for
    branch/commit/PR workflow, use the available MCP/devtools first. Only
    fall back to `gh` CLI when those tools are not available.
13. **Use conventional naming for git workflow** — Branch names should use
    conventional prefixes where appropriate: `feat/`, `fix/`, `chore/`,
    `docs/`, `refactor/`, `test/`, `build/`, `types/`, `style/`, `perf/`,
    `examples/`, `ci/`. Commit subjects and PR titles should use
    conventional-commit style.
14. **Default PR behavior** — If the current branch already contains the
    related work, assume the PR should be opened from the current branch
    to `main` unless the user explicitly asks otherwise.
15. **Always include a PR body** — PRs created for the user must include a
    body. If a related issue identifier is known, include the appropriate
    GitHub-style reference.
16. **Ask when requirements are unclear** — If requirements are ambiguous,
    ask a focused clarifying question instead of implementing a guessed
    solution. This project is in early design; many decisions are still
    open and the wrong choice is more expensive than a clarifying round trip.
17. **Prefer simple inline logic over trivial helpers** — Do not introduce
    tiny one-line helper/utility functions or throwaway `parse*` helpers
    for trivial one-off logic. Inline unless there is real reuse or a clear
    API boundary.
18. **Respect package boundaries** — Before adding code, check the "Owns" /
    "Does not own" lists above and the layout in `DESIGN.md` §8. If the new
    code does not fit an existing row, the design needs a conversation before
    the code does.

## Project Context & Learnings

This section captures project-specific knowledge, tool quirks, and lessons
learned during development.

### Tools & Dependencies

- Use `pnpm test:run` in automated/agent workflows. `pnpm test` starts watch
  mode and will hang automation.
- Run `pnpm build:native:dev` before `pnpm test:run` whenever Rust source
  has changed; the TS integration tests spawn the binary from the platform
  package directory and will use a stale binary otherwise.
- `pnpm test:run` now includes `pnpm test:native` (Rust unit tests via
  `cargo test`) before the TS vitest run. The Rust unit tests use the debug
  profile and are fast; no separate `cargo test` call is needed.
- The `v8` crate is patched: `scripts/prepare-v8.ts` unpacks the pinned
  crate into the gitignored `crates/vendor/v8` and applies
  `crates/patches/`. Every `pnpm *:native` script runs it first;
  plain `cargo` and rust-analyzer fail until `pnpm prepare:v8` has run once.
  Bumping `v8` means updating `VERSION` + `SHA256` in the script.
- Prefer `pnpm lint:fix` before manual lint cleanup.
- The pnpm catalog (`pnpm-workspace.yaml`) is the single source of truth
  for dev-dep versions. Reference deps as `"catalog:"` in package.json,
  not hard-coded versions.
- Node 24+ is required; `mise.toml` pins to 26 for development. CI uses 26.
- Engine tests never touch a socket: `test_io()` in `v8/testsupport.rs` gives a run an in-memory `HostLink` (`ChannelLink`) plus a `TestHost` that reads its `Outbound` messages and sends `Inbound` ones. `spawn_responder` receives and discards one message before calling the `respond` closure; a responder that must answer several calls uses `drain_bridge_calls` instead (see `bridge_call_exactly_at_limit_succeeds`). Every `CallJob` with a link also answers on it (`Outbound::Result`, or `Outbound::RunComplete` after an early Result), so a test that reads messages after another run finished must consume that run's completion first.
- The TS test suite should be green with zero failing tests. Run
  `pnpm test:run` for the live pass/skip counts — do not trust a hard-coded
  number here, it goes stale as PRs land. Any failure after a change is a
  regression. Remaining skips cover features not yet implemented and are
  unskipped as the corresponding phases land.

### Patterns & Conventions

- ESM only. No CJS anywhere.
- The handshake checks the npm package version (`scripts/build-native.ts` bakes it into the binary); host and binary ship in lockstep as a fixed version group. Build any binary Node connects to through that script, or set `ISO4_VERSION`.
- Use conventional branch prefixes and conventional-commit style commit
  subjects / PR titles.
- The public API of every package is what's exported from its
  `src/index.ts`. Tests import from `../src/index.js` (note the `.js`
  extension — required by NodeNext-style ESM resolution).
- Keep trivial one-off normalization and branching inline instead of
  extracting tiny helpers too early.
- If requirements are ambiguous, ask a focused clarifying question first.

### iso4-specific architectural rules

These are recurring decisions; deviating from them needs an explicit
conversation. Codified in `DESIGN.md` but worth keeping front-of-mind:

- **Only data crosses the sandbox boundary.** Functions never cross by
  value. V8 `ValueSerializer` enforces this naturally on exports; the
  bridge enforces it explicitly on host import calls. Note that "data" is
  everything V8's format carries — `Date`, `Map`, `Set`, `RegExp`, `Error`,
  typed arrays, cycles — not just JSON-shaped values.
- **User code is always ESM.** Results come back via `export default` /
  named `export`s, never via globals or `console`.
- **Globals are runtime-curated, block-listed not allowlisted.** The host may
  contribute any name that is not on the reserved list (JS built-ins plus the
  runtime's own web globals and `console`); `fetch` is not special-cased.
  Prefer `imports` for anything user code does not expect as a bare name.
  Changing what the runtime installs or reserves is a deliberate design
  decision recorded in `DESIGN.md` §4.2 / §4.2.1.
- **`iso4` has no HTTP client and no network policy.** Mechanical hygiene
  (header validation, URL parsing, body cap) lives in `iso4`. Real fetch
  behavior + policy lives in `@iso4/fetch` or in host code.
- **No callbacks across the boundary** in v1. No host-shipped callbacks,
  no event listeners on host objects. Functions passed as host-import
  arguments are rejected with `ERR_FUNCTION_ARGUMENT_NOT_SUPPORTED`. (The
  native `setTimeout`/`clearTimeout` globals are runtime-internal — their
  callbacks never cross the boundary; DESIGN.md §7 item 8.)
- **One execution model in this product.** `@iso4/sandbox` ships one API
  shape: independent runs against a prepared prefix (`prefix.call()`,
  plus one-off `sandbox.run()`). Warm instances make those
  runs cheap but are a transparent cache, not a second model — no session
  handle, no host-visible lifecycle. Do not add a session API or an
  in-process backend to `@iso4/sandbox`. See DESIGN.md §9.1 and §13.1.
- **Two-process is the only backend.** The Rust subprocess provides
  crash isolation critical for untrusted code. There is no
  `SandboxOptions.backend` flag and no plan to add one in this package.
- **V8 `ValueSerializer` is irreplaceable for JS values.** Cap'n Proto,
  MessagePack, and similar cannot replace it for bridge/export payloads
  because they don't know V8's type system. They can only wrap V8 bytes as
  opaque `Data` blobs — net overhead, not savings. The current
  length-prefixed frame format is already appropriately minimal.
- **Memory watermarks measure the iso4 child's RSS against the
  container limit minus the host reserve.** Both capacity lines (the
  eviction budget, the admission line) compare the runtime child's own
  RSS with lines drawn from `limit − hostReserveMb`. The LIMIT is still
  the container's (cgroup, else host total); the Node host is not
  measured, `hostReserveMb` is what it is assumed to use. Do not wire a
  line to container usage (cgroup `memory.current`) — that counts Node
  twice.

### Common Mistakes to Avoid

- Do not write multi-sentence narrative comment blocks in code. A comment
  states the one constraint the code cannot show — one or two short lines.
  Rationale essays belong in DESIGN.md, the commit message, or the PR, not
  above the statement. (The codebase still carries old blocks like this;
  do not add more, and shorten them when you touch one anyway.)
- Do not reference GitHub issues or PRs (`#123`-style) in code comments —
  that history belongs in the commit message and the PR. Remove old
  references when you touch a comment that has one. The gitignored
  `internal/` notes are the exception and may cite issues freely.
- Do not use `eprintln!` in `crates/`: it panics when the write fails, and a
  release build aborts on panic. Log with `iso4_core::log!` (`crate::log!`
  inside core), which drops the line instead.
- Do not write an `unsafe` block or `unsafe impl` without a `// SAFETY:`
  comment above it that states the invariant making it sound. If you cannot
  state one, the code needs a fix, not a comment.
- Do not silence a lint with a bare `#[allow]`. Use
  `#[expect(lint, reason = "...")]`, which fails once the lint stops firing;
  keep `allow` (with a reason) only where the lint fires on some targets or
  cfgs and not others, as in `build.rs`. The older `allow`s that only gained
  a reason move to `expect` when you touch them.
- Do not use `unwrap()` or `expect()` in `crates/` outside tests: return
  the error. Where the value rests on a real invariant, keep
  `expect("<the invariant>")` under an item-level
  `#[expect(clippy::expect_used, reason = "...")]`. Outside test and bench
  code, a module-level `#![expect(...)]` marks a module not yet reworked; do
  not add new ones. rusty_v8's `UniquePtr::unwrap` is not a lint target but
  follows the same rule.
- Do not trust a local clippy pass alone: CI runs the newest stable, which
  can know lints an older local toolchain (Homebrew's, say) does not.
- Do not use `pnpm test` in automation.
- Do not create tiny helper/utility functions or `parse*`/`normalize*`
  wrappers for trivial one-off logic.
- Do not guess when the requested behavior or scope is unclear.
- Do not import from a sibling package's internals. Use its public
  `package.json` exports. If something needs to be shared between sibling
  packages, that's a design discussion (not just a refactor).
- Do not silently install new top-level globals into a prepared prefix's
  context at run time — that breaks the invariant that the declared prefix
  shape is the full surface the prefix was validated against. Surface with
  `ERR_UNDECLARED_BINDING` instead.
- Do not add a default HTTP client to `iso4`. Sandbox network access
  must be deny-by-default.
- Do not add ad-hoc inline JS preludes for `console`, `crypto`, or `fetch`.
  Runtime-owned surface is installed natively (`install_console`,
  `webtypes::install_with_streams`) into the build-time snapshot, and
  `fetch` is just a host-configured bridge global/function rather than a
  special always-installed runtime stub.
- Do not read the clock from JS shims. The frozen clock is V8's own
  platform clock (`clock_platform.cc` → `webtypes::FrozenClock`, data slot
  0); `Date`, `Intl` and `Temporal` stay the unmodified builtins.
- Do not build a debug V8 (`V8_FORCE_DEBUG`, or `V8_FROM_SOURCE` under a
  debug cargo profile): `clock_platform.cc` sizes `DefaultPlatform` from
  the release headers, and a debug V8 lays `base::Mutex` out differently.
- Do not create an isolate with V8's stock snapshot (`CreateParams::default()`,
  `Isolate::create_params()`), even in tests: use
  `snapshot::create_params()`. Mixing the two in one process corrupts V8's
  shared read-only heap. A new native callback installed into the snapshot
  context must be added to `snapshot.rs`'s external-references table, and it
  reads per-instance state from an isolate slot, never from a baked `External`.
- Do not add a syscall to the child's work after startup without adding it
  to the seccomp list in `crates/server/src/hardening.rs` for both x86_64
  and aarch64, including calls the vDSO normally answers (`gettimeofday` on
  both, `time` on x86_64 only, which aarch64 does not have) and calls a std
  or libc call makes (`fs::metadata`/`read_to_string` = `statx`,
  `set_nonblocking` = `ioctl`, `peer_addr` = `getpeername`, none on the
  list): on Linux anything off the list ends the child. A file the child
  reads after `Engine::preload` must also be in its Landlock rules.
- Do not forget to run `pnpm changeset` when a PR changes user-visible
  behavior in a published package. Internal-only changes (refactors,
  tests, docs) do not need one.
- Do not write a long changeset. It becomes the package's `CHANGELOG.md`
  entry and the body of its GitHub release, so it is release notes rather
  than a commit message: one conventional-commit line,
  then at most two sentences covering what a reader will notice or has to
  do differently. Rationale, mechanism, measurements and file names go in
  the commit message and the PR. See `.changeset/README.md`.
- Do not add Cap'n Proto, MessagePack, or similar as the IPC serialization
  format. V8 `ValueSerializer` is the only correct format for JS values
  crossing the sandbox boundary. The wire envelope (4-byte length + 1-byte
  type) is already minimal; don't wrap it in a schema library.
- Do not use `num-bigint` (or any other arbitrary-precision crate) for BigInt
  handling. V8's serialization format carries BigInts natively in both
  directions, so no base conversion — and no crate — is needed anywhere.
- Do not add an in-process (NAPI) backend to `@iso4/sandbox`, as a
  `SandboxOptions.backend` flag or otherwise (DESIGN.md §9.1). rusty_v8
  cannot be used in-process with Node and would need a separate C++
  embedding.
