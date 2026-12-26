---
name: hotlap
description: Investigate why a program is slow, inspect saved captures and flamegraphs, and compare before-and-after profiles using Hot Lap (hotlap / cargo hotlap).
---

# Hot Lap

Use Hot Lap (`hotlap` and `cargo hotlap`) to find bottlenecks, check capture quality, follow up with memory/syscall/off-CPU evidence, and compare changes against equivalent workloads.

## Investigation workflow

1. **Pick the right question and save each run to a distinct `--out` directory** (reusing `--out` or the default `hotlap-runs/latest` clears previous generated artifacts on successful preflight):
   - CPU hotspots / call paths: `hotlap cpu` (or `cargo hotlap cpu`)
   - Allocations, peak live heap, temporary allocs, leaks: `hotlap memory` (alias: `heap`)
   - Syscall counts and cumulative duration: `hotlap latency` (alias: `syscalls`)
   - Waiting threads / scheduler delays: `hotlap offcpu`
   - Async runtime tasks or worker threads: `hotlap async` (defaults to OS worker threads unless `--async-backend hstl` or `tokio-console` is enabled)

2. **Record with `--json` for structured evidence**, then inspect the saved directory without dumping raw SVGs or full logs into context:

```sh
hotlap cpu --json --out hotlap-runs/before -- COMMAND ARGS
hotlap plumbing summarize hotlap-runs/before --json
hotlap analyze hotlap-runs/before top --self --limit 10 --json
hotlap analyze hotlap-runs/before top --limit 10 --json
hotlap analyze hotlap-runs/before search PATTERN --json
hotlap analyze hotlap-runs/before summary --json
```

   For Rust targets, use `cargo hotlap` (defaults to `--release`, or `bench` for `--bench`/`--unit-bench`; keep debug info enabled with `--profile profiling` when `[profile.profiling]` is configured in `Cargo.toml`):

```sh
cargo hotlap --profile profiling cpu --out hotlap-runs/cargo-before -- ARGS
cargo hotlap memory --example demo --out hotlap-runs/example-heap
hotlap cpu --pid PID --duration-secs 30 --out hotlap-runs/attach
```

   Target/feature flags (`-p`/`--package`, `--bin`, `-b`, `--example`, `--test`, `--unit-test`, `--unit-test-kind`, `--bench`, `--unit-bench`, `-F`/`--features`, `--no-default-features`, `--manifest-path`, `--release`, `--dev`, `--profile`, `--target`) work before or after the profile kind.

3. **Read the saved capture before trusting a hotspot.** A completed capture writes `run.json`, `summary.txt`, `summary.json`, and (schema v1) `capture.json`, plus recorder-specific artifacts:
   - `run.json`: `actual_backend`, `measurement`, `record_target`, `exit_status`, `diagnostics`, `tool_versions`.
   - `capture.json`: multi-collector record. Check `series` (each with quantity, unit, method, source, window, clock, process lifetime, execution unit, stack, uncertainty, coverage), `diagnostics`, `exit_status`, and any `legacy_manifest`.
   - `summary.json`: per-measurement results plus `capabilities`, `warnings`, and `workload_outcome` where the recorder provides them.

4. **Check data quality and avoid misattribution** (see the checklist below).

5. **Follow the evidence to a second measurement when CPU alone does not explain wall time:**

```sh
hotlap memory --out hotlap-runs/heap -- COMMAND ARGS
hotlap latency --out hotlap-runs/syscalls -- COMMAND ARGS
hotlap offcpu --out hotlap-runs/waits -- COMMAND ARGS
hotlap async --out hotlap-runs/workers -- COMMAND ARGS
hotlap plumbing summarize hotlap-runs/heap --json
hotlap plumbing summarize hotlap-runs/syscalls --json
hotlap plumbing summarize hotlap-runs/waits --json
```

   Running another profiling command re-executes the workload (except CPU `--pid`/`--tid`/`--threads-of-pid` attach and Linux `memory --pid` attach, which attach to an existing process).

6. **Compare before and after on equivalent workloads:**

```sh
hotlap cpu --json --out hotlap-runs/after -- COMMAND ARGS
hotlap analyze hotlap-runs/before diff hotlap-runs/after --self --json
```

   `diff` reports percentage-point share deltas, not elapsed-time speedups. It rejects incompatible units, quantities, or scopes. Verify actual wall-time/throughput improvements with repeated unprofiled runs on matched inputs, build flags, and warmup, and note whether memory or waits regressed.

## Analyze recorded stacks

`hotlap analyze <dir|stacks.folded>` reads recorded folded stacks directly and prefers the source stacks declared in the capture over rendering. An Inferno SVG is still accepted, but only as a legacy fallback with fidelity caveats: pruning can omit narrow frames and reassign their self weight to visible ancestors, and the import lacks exact recursion counts, sample order, timestamps, allocation lifetimes, scheduling waits, and recorder loss metadata.

```sh
hotlap analyze hotlap-runs/before top --self --limit 10 --json
hotlap analyze hotlap-runs/before summary --min-percent 0.5 --categories rules.json --json
hotlap analyze hotlap-runs/dual --lane tasks_busy top --json
hotlap analyze stacks.folded top --self
hotlap analyze hotlap-runs/before diff hotlap-runs/after --self --json
```

- Modes: `top [--self]`, `search PATTERN [--self]`, `syscalls`, `summary`, `diff AFTER [--self]`.
- `--lane` selects one measurement in a multi-lane capture, for example `tasks_busy`, `tasks_scheduled`, `stitched_os_threads`, or `os_threads`. A diff uses the same lane in both inputs.
- `--min-percent` filters small rows (defaults: `1` for report/`top`/`syscalls`, `0` for `search`, `0.01` for `diff`).
- `--categories RULES.json` applies ordered case-insensitive substring rules, for example `[{"name":"Parsing","contains":["parse_record"]}]`; the first match wins before the built-in fallback.
- `--limit N` caps rows per table (default `10`); `--json` returns the structured report.

## Data-quality and non-misattribution checklist

- [ ] Check `run.json`, `capture.json`, and `summary.json` first, including `warnings`, `exit_status`, `workload_outcome`, and — for HSTL captures — `instrumentation` (`instrumentation`, `coverage`, `tokio_unstable`, `capabilities`). For `tokio-console` captures, inspect `scope` (`tasks`) and `scope_note` in `summary.json` and the measurement scope in `run.json`.
- [ ] Do not report `selected_futures` (`instrumented_futures`) or `enabled_spans` (`tracing_spans`) as runtime-wide task observation. When `capabilities.runtime_wide_task_observation` is `false`, third-party spawned tasks are unattributed; `tracing_spans` can also include synchronous or `Drop`-time enters rather than exact task polls.
- [ ] Confirm the sampled process and threads actually did the work. Launchers, shells, and managed runtimes (JVM/Python/Node) can obscure application frames. Hot Lap 0.2.0 supports optional Tokio task profiling, not JVM/Python/Node.js runtime profilers.
- [ ] Never sum overlapping Linux `perf` loss counters: `lost_records`, `lost_samples`, `dropped_samples`. They can overlap; report each separately.
- [ ] Never sum `tasks_busy` + `tasks_scheduled`, or totals across lanes, as wall time. Each lane has its own scope, unit, and zoom scale.
- [ ] For Linux `bpftrace`, check `workload_outcome`. Reaching `--duration-secs` (default `3600`) reports `"duration_limited"` and can still exit `0`. Exclude incomplete workloads from comparisons.
- [ ] In `tokio-console` captures, `block_on` root tasks inflate `scheduled_ns` (the `ParkThread` waker emits no task waker events). Hot Lap flags them, ranks by `busy_ns`, and excludes them from `stacks.tasks.scheduled.folded` and `capture.json` `tasks_scheduled`.
- [ ] For `macos_heap`, the `leaks` recorder exit status is separate from the workload exit status (`leaks` exits `1` when it finds leaks, `0` when clean). Check `capture.json` and `summary.json` to confirm the workload finished and the memgraph was captured.
- [ ] Distinguish observed measurements from suspected causes. Do not diagnose a mutex, I/O, memory-bandwidth, or Tokio problem from a single symbol name. Prefer `hotlap analyze --json` over parsing SVGs.
- [ ] Nonzero workload exits can still preserve artifacts when a valid raw profile was recorded; inspect `exit_status` and `tool-errors.log`.

## Multi-collector and async captures

- `capture.json` (schema v1) sits alongside `run.json` and `summary.json` and records each collector's series, units, windows, and coverage. Use it instead of assuming one recorder per run.
- **Stable Tokio profiling (`--async-backend hstl`, no `tokio-console` or `tokio_unstable` needed):** Pass `--async-backend hstl` explicitly (`auto` does not select it). Hot Lap sets `HOTLAP_STITCH_LOG` (`profile.raw.task-stitch.hstl`) and `HOTLAP_RUNTIME_METRICS_LOG` (`profile.raw.runtime-metrics.jsonl`) for targets instrumented with `hotlap-tokio` (`TaskStitchRecorder::instrument` / `spawn`, `RuntimeMetricsRecorder::spawn_sampler`, optional `features = ["tracing"]` using static `[span] <target>::<name>` metadata). Add `--with-os-threads` to also capture OS worker-thread scheduling (and stitched stacks on macOS):

```sh
hotlap async --async-backend hstl --out hotlap-runs/hstl -- ./my-app
hotlap async --async-backend hstl --with-os-threads --out hotlap-runs/hstl-dual -- ./my-app
cargo hotlap async --async-backend hstl --out hotlap-runs/hstl-cargo
```

- **Opt-in runtime-wide hooks (`cargo hotlap async --runtime-hooks`):** For targets enabling `hotlap-tokio`'s `runtime-hooks` feature and calling `recorder.install(&mut builder)`, pass `--runtime-hooks`. It preserves existing `CARGO_ENCODED_RUSTFLAGS`/`RUSTFLAGS`/`.cargo/config.toml` flags, appends `--cfg tokio_unstable` only if absent, and builds in an isolated `<target_dir>/hotlap-runtime-hooks` (unless `CARGO_TARGET_DIR` is set). Hot Lap never injects `--cfg tokio_unstable` automatically. Works on stable Rust:

```sh
cargo hotlap async --async-backend hstl --runtime-hooks --out hotlap-runs/runtime-hooks
```

- **Machine-readable scope in HSTL `summary.json`:** Inspect `instrumentation` before describing HSTL async coverage (`tokio-console` `summary.json` files have no `instrumentation` object; use their `scope` and `scope_note` fields and `run.json` measurement scope instead):
  - `instrumentation`: `instrumented_futures`, `tracing_spans`, `runtime_metrics`, `runtime_hooks`, `os_threads`, or `none`.
  - `coverage`: `selected_futures`, `enabled_spans`, `runtime_wide`, `os_threads_only`, or `none`.
  - `tokio_unstable`: `true` or `false`.
  - `capabilities`: `runtime_metrics`, `poll_intervals`, `os_thread_attribution`, `runtime_wide_task_observation`, `scheduling_delay`, `wake_attribution`.
  Never describe `selected_futures` or `enabled_spans` as runtime-wide task observation (`capabilities.runtime_wide_task_observation` is `false`).
- **Optional `tokio-console` integration:** When Hot Lap is built with `--features tokio-console` and the target enables `console-subscriber` + `--cfg tokio_unstable`, `hotlap async --with-os-threads` captures OS worker-thread scheduling alongside gRPC task metrics into one multi-lane flamegraph:

```sh
hotlap async --async-backend tokio-console --with-os-threads --out hotlap-runs/dual -- ./my-app
```

- `hotlap-tokio` writes HSTL v2 binary stitch logs (v1 and legacy JSONL still parse):

```sh
hotlap plumbing parse hstl summary hotlap-runs/hstl/profile.raw.task-stitch.hstl --json
hotlap plumbing summarize hotlap-runs/hstl/profile.raw.task-stitch.hstl
```

## Replay existing recordings

```sh
hotlap plumbing fold INPUT.perf.data > stacks.folded
hotlap plumbing fold --no-count-periods INPUT.perf.data > samples.folded
hotlap plumbing flamegraph INPUT.perf.data -o flamegraph.svg
hotlap plumbing perf-script INPUT.perf.data > perf.script
hotlap plumbing parse perf summary INPUT.perf.data --limit 20 --json
hotlap plumbing fold --xctrace-pid PID profile.raw.xctrace.xml > xctrace-stacks.folded
hotlap plumbing flamegraph --xctrace-pid PID profile.raw.xctrace.xml -o xctrace-cpu.svg
```

- Keep recordings unchanged while processing.
- For `perf.data`, symbols (`rust-addr2line` default; `addr2line` preflights and runs optional `hotlap-addr2line`), sample-period weighting (`--no-count-periods` weights each sample as `1`), and DWARF inline frames (`--no-inline` disables them) default on.
- For `xctrace` XML replay without Xcode, read the recorded PID from `xctrace-target.pid` (launched runs) or `command.txt` (attach runs).

## Error contracts

- On failure, every `--json` command (including parse errors) prints `{"status":"failed","error":"...","reason":"...","stage":"...","exit_code":...}` on stdout and exits nonzero.
- A completed capture with a failing workload returns the manifest plus the workload's nonzero exit code.

## Platform behavior & prerequisites

- **Required host tools must be on `PATH`** (Hot Lap does not fall back to unpinned `nix shell`). Unsupported non-default profiling controls are rejected before clearing `--out` or launching the workload.
- **Linux**: `cpu` uses `perf` (accepts `--frequency`, `--event default|cpu-clock|task-clock|cycles`, `--call-graph dwarf|fp`, `--no-symbols`, `--symbolizer rust-addr2line|addr2line`, `--pid`, `--tid`, `--threads-of-pid`); `memory` uses `heaptrack` + `heaptrack_print` (supports command launch or `--pid` attach; attach requires `gdb`, ptrace access such as `ptrace_scope = 0`, `zstd` or `gzip`, and dynamic `libc`/`libdl`; attach-window-only accounting, `libheaptrack_inject.so` stays loaded until exit, and upstream detach instability risk); `latency` uses `strace` (ranked by cumulative duration in both `summary.txt` and `summary.json`); `offcpu`/`async` auto-probe `perf sched` (wait totals, no stacks) then `bpftrace` (kernel switch-out stacks + SVG, bounded by `--duration-secs`), overridable with `--offcpu-method perf-sched|bpftrace`.
- **macOS**: `cpu` uses `xctrace` CPU Profiler (command or `--pid` attach; unsets `DEVELOPER_DIR` so Nix SDK shells still find Xcode; rejects Linux-only controls and `--duration-secs` on launched commands; preserves the weight unit in `run.json`); `latency` uses `xctrace` System Trace (`syscall`); `offcpu`/`async` use `xctrace` System Trace (`thread-state` + `context-switch-sample`, writing `stacks.folded` and `flamegraph.svg` when user-space blocked stacks are present); `memory` uses `leaks` + `malloc_history` with `MallocStackLoggingNoCompact=1` (leave `MallocStackLogging` unset; captures on first stop from `libLeaksAtExit.dylib`; preserves the normal nonzero workload exit status; excludes VM regions from peak live heap).
- `--duration-secs` (default `3600`, supported on both `hotlap` and `cargo hotlap`) bounds CPU attachment, Linux memory attachment (`memory --pid`), Linux `bpftrace` runs, and `tokio-console` or dual `hstl --with-os-threads` async captures only. `--tid` and `--threads-of-pid` are CPU-only. Standalone `--async-backend hstl` rejects `--duration-secs` before launching; `perf sched` and launched CPU workloads are not stopped by it. Compare CPU flamegraphs only when their weight units match (`cycles` vs `nanoseconds` vs `samples`).
- Keep artifacts inside the workspace rather than `/tmp`, and review raw traces/logs before sharing (they can contain arguments, paths, symbols, and output).
