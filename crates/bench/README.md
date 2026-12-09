# iso4-bench

A benchmark tool, not the shipped Rust host. It links `iso4-core` in process and plays the
host: it submits one-off runs and warm prefix calls through the public `Engine` API, answers
every host call (`hostWait`) after a fixed latency from one timer thread (no network), drives
a closed loop of N workers, and prints one JSON line per cell in the crowd harness's schema
(`internal/data/cpu-pr3-2026-12-09/agg.py` reads it; `bin` = `rust-<build>`).

Plan: `internal/CPU_GAPS_RESEARCH.md` Part B, steps 1 and 2, plus cells N1 and N3.

Not a default workspace member: plain `cargo build/test/clippy` of the workspace skip it.

## Build

```sh
cargo build --release --manifest-path crates/Cargo.toml -p iso4-bench
# against another core revision, Linux, in Docker:
internal/data/cpu-bench-2026-12-09/build.sh main pr405 pr3
```

## Run a cell

One cell per process. The JSON line goes to stdout, engine logs to stderr.

```sh
iso4-bench --wl fixed --c 8 --seconds 10                 # cell 1a (with docker --cpus=1)
iso4-bench --wl pfetch --c 32 --seconds 10               # cell 7c
iso4-bench --wl pfetch --c 1 --warm 0 --calls 2000 --tier-bucket 50 --cell N1
iso4-bench --wl ping --host-calls 100 --wait-ms 0 --c 1 --cell N3
```

Workloads and JS sources are those of `internal/data/cpu-pr3-2026-12-09/pod/crowd.mjs`:
`fixed small fetch slow mix pfixed pfetch pmix both bothfetch`, plus `ping` (one prefix call
making `--host-calls` host calls). Defaults as there: 30 + 1 warm-up calls, 10 s window,
750,000 loop iterations, 20 ms host latency (200 for `slow`), limits `cpuTimeMs 5000,
wallTimeMs 60000`. In flight is capped by `--maxc`, else by `Engine::slot_allowance()`.

Fields that differ from the Node-hosted line: `nodeCpuMsPerRun` is null; the `child*` fields
describe this process, which holds the engine (load generator and timer thread included).
Extra fields: `host`, `vcswPerRun`, `ivcswPerRun`, `warmBusyMax`, `stats`; for `ping` the
per-host-call costs; with `--tier-bucket` a `tier` object (counted CPU per call by call
index, mean and p50 per bucket; `--warm 0` runs no warm-up, so bucket 0 starts at the cold call).

Whole process vs engine only (Linux; null on macOS): `childCpuMsPerRun`, `vcswPerRun`,
`ivcswPerRun` and the `proc*`/`vcsw*`/`ivcsw*PerHostCall` fields cover the whole process, bench
threads included. The `engine*` fields subtract the bench's own threads over the window (workers,
sampler, main, `bench-timer`); `timerVcswPerHostCall` is the timer thread alone. `childThreads*`
count threads except those named `bench-*`; main is counted. Engine work also runs on the subtracted
threads (`engine.run`/`prefix_run` admission on workers, `RunHandle::deliver` on the timer): engine
only is a lower bound, whole process an upper bound.

For `ping`, `--host-calls 0` is a baseline call with no host call (per-host-call fields null). The
cost per host message is the slope of `usPerCall` (or `engineCpuMsPerRun`) between K values, not
`usPerHostCall` at K=1, which includes the fixed per-call cost.

Known effects:

- The gate is FIFO (tickets, as the Node host's `SlotPool`) and polls `slot_allowance()` every 5 ms (nothing notifies when it grows): with c above the cap each waiter adds up to 200 voluntary switches/s, plus one per release or admission, to `vcswPerRun` (`engineVcswPerRun` excludes them).
- The bench runs without the OS sandbox; Node-hosted cells run with it unless `ISO4_NO_OS_SANDBOX=1`.
