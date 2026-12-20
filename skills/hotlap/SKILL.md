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
   - Async runtime OS worker threads: `hotlap async` (measures OS threads, not individual tasks/futures)

2. **Record with `--json` for structured evidence**, then inspect the saved directory without dumping raw SVGs or full logs into context:

```sh
hotlap cpu --json --out hotlap-runs/before -- COMMAND ARGS
hotlap plumbing summarize hotlap-runs/before --json
hotlap analyze hotlap-runs/before top --self --limit 10 --json
hotlap analyze hotlap-runs/before top --limit 10 --json
hotlap analyze hotlap-runs/before search PATTERN --json
hotlap analyze hotlap-runs/before summary --json
```

   For Rust targets, use `cargo hotlap` (defaults to `--release`, or `bench` for `--bench`/`--unit-bench`; keep debug info enabled with `--profile profiling` when `[profile.profiling]` is configured):

```sh
cargo hotlap --profile profiling cpu --out hotlap-runs/cargo-before -- ARGS
cargo hotlap memory --example demo --out hotlap-runs/example-heap
hotlap cpu --pid PID --duration-secs 30 --out hotlap-runs/attach
```

   Target/feature flags (`-p`/`--package`, `--bin`, `-b`, `--example`, `--test`, `--unit-test`, `--unit-test-kind`, `--bench`, `--unit-bench`, `-F`/`--features`, `--no-default-features`, `--manifest-path`, `--release`, `--dev`, `--profile`, `--target`) work before or after the profile kind.

3. **Check capture quality before trusting a hotspot:**
   - Read `run.json` (`actual_backend`, `measurement`, `record_target`, `exit_status`, `diagnostics`, `tool_versions`).
   - Confirm the target process and threads actually did the work (launchers, shells, or managed runtimes like JVM/Python/Node can obscure application frames — Hot Lap 0.1.0 has no runtime-specific profiler integration).
   - Check sample count, recorded time span, unresolved symbols, and Linux perf loss counters (`PERF_RECORD_LOST`, non-BPF `PERF_RECORD_LOST_SAMPLES`, BPF dropped-sample payloads — reported separately because they may overlap; do not sum them).
   - Check `workload_outcome` in `summary.json` for Linux `bpftrace`: hitting `--duration-secs` can exit `0` with `"workload_outcome": "duration_limited"`. Exclude incomplete captures from comparisons.
   - Nonzero workload exits still preserve artifacts when a valid raw profile was recorded; inspect `exit_status` and `tool-errors.log`.

4. **Follow the evidence to a second measurement when CPU alone does not explain wall time:**

```sh
hotlap memory --out hotlap-runs/heap -- COMMAND ARGS
hotlap latency --out hotlap-runs/syscalls -- COMMAND ARGS
hotlap offcpu --out hotlap-runs/waits -- COMMAND ARGS
hotlap async --out hotlap-runs/workers -- COMMAND ARGS
hotlap plumbing summarize hotlap-runs/heap --json
hotlap plumbing summarize hotlap-runs/syscalls --json
hotlap plumbing summarize hotlap-runs/waits --json
```

   Running another profiling command re-executes the workload (except CPU `--pid`/`--tid`/`--threads-of-pid` attach).

5. **Compare before and after on equivalent workloads:**

```sh
hotlap cpu --json --out hotlap-runs/after -- COMMAND ARGS
hotlap analyze hotlap-runs/before diff hotlap-runs/after --self --json
```

   `diff` reports percentage-point share deltas, not elapsed-time speedups. Verify actual wall-time/throughput improvements with repeated unprofiled runs on matched inputs, build flags, and warmup, and note whether memory or waits regressed.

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

## Analysis flags and contracts

- `hotlap analyze` accepts either an Inferno SVG with exact frame geometry or a run directory containing `flamegraph.svg` (use `hotlap plumbing summarize <dir>` for captures without a flamegraph).
- Modes: `top [--self]`, `search PATTERN [--self]`, `syscalls` (Linux kernel prefixes and exact Darwin syscall/trap wrappers), `summary` (exclusive categories), `diff AFTER [--self]`.
- Flags (valid before or after the mode): `--json`, `--limit N` (default `10`), `--min-percent P` (defaults: `1` for report/`top`/`syscalls`, `0` for `search`, `0.01` for `diff`), `--categories RULES.json` (ordered case-insensitive substring rules, e.g. `[{"name":"Parsing","contains":["parse_record"]}]`; first match wins before built-in fallback).
- On failure, every `--json` command (including parse errors) prints `{"status":"failed","error":"..."}` on stdout and exits nonzero. Remember a completed capture with a failing workload also returns the manifest plus the workload's nonzero exit code.
- Also available via `hotlap profile --kind <cpu|memory|heap|offcpu|latency|syscalls|async> -- COMMAND ARGS`.

## Platform behavior & prerequisites

- **Required host tools must be on `PATH`** (Hot Lap does not fall back to unpinned `nix shell`). Unsupported non-default profiling controls are rejected before clearing `--out` or launching the workload.
- **Linux**: `cpu` uses `perf` (accepts `--frequency`, `--event default|cpu-clock|task-clock|cycles`, `--call-graph dwarf|fp`, `--no-symbols`, `--symbolizer rust-addr2line|addr2line`, `--pid`, `--tid`, `--threads-of-pid`); `memory` uses `heaptrack` + `heaptrack_print`; `latency` uses `strace` (ranked by cumulative duration in both `summary.txt` and `summary.json`); `offcpu`/`async` auto-probe `perf sched` (wait totals, no stacks) then `bpftrace` (kernel switch-out stacks + SVG, bounded by `--duration-secs`), overridable with `--offcpu-method perf-sched|bpftrace`.
- **macOS**: `cpu` uses `xctrace` CPU Profiler (command or `--pid` attach; unsets `DEVELOPER_DIR` so Nix SDK shells still find Xcode; rejects Linux-only controls and `--duration-secs` on launched commands; preserves weight unit in `run.json`); `latency` uses `xctrace` System Trace (`syscall`); `offcpu`/`async` use `xctrace` System Trace (`thread-state` + `context-switch-sample`, writing `stacks.folded` and `flamegraph.svg` when user-space blocked stacks are present); `memory` uses `leaks` + `malloc_history` with `MallocStackLoggingNoCompact=1` (leave `MallocStackLogging` unset; captures on first stop from `libLeaksAtExit.dylib`; preserves normal nonzero workload exit status; excludes VM regions from peak live heap).
- `--duration-secs` (default `3600`, supported on both `hotlap` and `cargo hotlap`) bounds CPU attachment and Linux `bpftrace` runs only. Compare CPU flamegraphs only when their weight units match (`cycles` vs `nanoseconds` vs `samples`).
- Keep artifacts inside the workspace rather than `/tmp`, and review raw traces/logs before sharing (they can contain arguments, paths, symbols, and output).
