---
name: hotlap
description: Use Hot Lap for CPU, allocation, off-CPU and syscall profiling, perf.data folding, flamegraphs, hotspot analysis and profile comparisons.
---

# Hot Lap

Prefer Hot Lap for CPU, heap/memory, off-CPU, async worker, and syscall profiling, `perf.data` / `xctrace` processing, and flamegraph analysis. Use the installed `hotlap` / `cargo hotlap` binaries or this checkout's `devenv` workflow. Consult subcommand `--help` for full options.

## Capture

Use distinct `--out` directories per run (default is `hotlap-runs/latest`; rerunning into the same directory clears prior generated artifacts):

```sh
hotlap cpu --out artifacts/cpu -- COMMAND ARGS
hotlap memory --out artifacts/heap -- COMMAND ARGS
hotlap offcpu --out artifacts/offcpu -- COMMAND ARGS
hotlap latency --out artifacts/syscalls -- COMMAND ARGS
hotlap async --out artifacts/async -- COMMAND ARGS
hotlap cpu --pid PID --duration-secs 120 --out artifacts/attach
cargo hotlap --profile profiling cpu --out artifacts/cargo-cpu -- ARGS
```

Aliases and flags:

- `hotlap heap` aliases `hotlap memory`; `hotlap syscalls` aliases `hotlap latency`; `hotlap profile --kind <cpu|memory|heap|offcpu|latency|syscalls|async>` is the explicit form.
- Pass `--json` to print the `run.json` manifest on stdout (and `{"status":"failed","error":"..."}` on failure) while capturing workload stdout/stderr into logs. Use `--name LABEL` to tag a run.
- **Linux**: `cpu` uses `perf` (supports `--frequency`, `--event default|cpu-clock|task-clock|cycles`, `--call-graph dwarf|fp`, `--no-symbols`, `--symbolizer rust-addr2line|addr2line`, plus `--pid`, `--tid`, `--threads-of-pid`); `memory` uses `heaptrack` + `heaptrack_print`; `latency` uses `strace`; `offcpu`/`async` auto-probe `perf sched` (wait totals, no stacks) then `bpftrace` (kernel switch-out stacks + SVG, bounded by `--duration-secs`), overridable via `--offcpu-method perf-sched|bpftrace`.
- **macOS**: `cpu` uses `xctrace` CPU Profiler (command or `--pid` attach; rejects Linux-only flags and `--duration-secs` on launched commands); `latency` uses `xctrace` System Trace (`syscall`); `offcpu`/`async` use `xctrace` System Trace (`thread-state` + `context-switch-sample`, emitting `stacks.folded` and `flamegraph.svg` for user-space blocked stacks when observed); `memory` uses `leaks` + `malloc_history` with `MallocStackLoggingNoCompact=1` (leave `MallocStackLogging` unset; preserves normal nonzero workload exit status; excludes VM regions from peak live heap).
- **`cargo hotlap`**: supports `cpu`, `memory`/`heap`, `offcpu`, `latency`/`syscalls`, `async`. Defaults to `--release` (or `bench` for `--bench`/`--unit-bench`); `--profile profiling` requires `[profile.profiling]` in `Cargo.toml`. Build with debug info enabled. Target flags (`--bin`, `--example`, `--test`, `--unit-test`, `--bench`, `--unit-bench`, `-p`/`--package`, `--manifest-path`) work before or after the profile kind.
- `--duration-secs` (default `3600`) bounds CPU attachment and Linux `bpftrace` off-CPU runs, not other launched workloads; bound long workloads themselves. Keep artifacts in the project directory rather than `/tmp`, and time the profiled run instead of repeating it solely for timing. Compare CPU flamegraphs only with matching weight units (`cycles` vs `nanoseconds` vs `samples`).

## Existing Data

```sh
hotlap plumbing fold INPUT.perf.data > stacks.folded
hotlap plumbing flamegraph INPUT.perf.data -o flamegraph.svg
hotlap plumbing perf-script INPUT.perf.data > perf.script
hotlap plumbing parse perf summary INPUT.perf.data --limit 10
hotlap plumbing summarize ARTIFACT_DIR
hotlap plumbing fold --xctrace-pid PID profile.raw.xctrace.xml > xctrace-stacks.folded
hotlap plumbing flamegraph --xctrace-pid PID profile.raw.xctrace.xml -o xctrace-cpu.svg
```

- Prefer direct folding/rendering over `perf script | inferno-collapse-perf | inferno-flamegraph`; export `perf-script` text only when needed.
- Symbols (`rust-addr2line` default; `addr2line` uses optional `hotlap-addr2line`) and DWARF inline frames default on (`--no-symbols`, `--no-inline` disable them). Keep recordings unchanged while processing.
- `plumbing parse perf summary` and `plumbing summarize` accept `--json`.
- Perf summaries report `PERF_RECORD_LOST`, non-BPF `PERF_RECORD_LOST_SAMPLES`, and BPF dropped-sample payloads separately; these channels may overlap, so never sum or deduplicate them as unique physical loss.
- For `xctrace` XML replay without Xcode, get the PID from `xctrace-target.pid` (launched runs) or `command.txt` (attach runs).

## Analyze Without Loading SVG

Start with `hotlap analyze FILE.svg` for inclusive/self hotspots, exclusive categories, and syscalls. Counts use Inferno's exact sample ranges (SVGs without exact Inferno geometry are rejected); `--self` means deepest visible frames.

Append a mode for focused output:

```text
top [--self]
search PATTERN [--self]
syscalls
summary
diff AFTER.svg [--self]
```

Shared flags (valid before or after mode): `--json`, `--limit N` (default `10`), `--min-percent P` (defaults: `1` for report/`top`/`syscalls`, `0` for `search`, `0.01` for `diff`), `--categories RULES.json`. Rules are ordered, case-insensitive substring matches (`[{"name":"SQLite","contains":["sqlite","diesel"]}]`); first match wins before built-in fallback. Category totals stay complete; `--limit`/`--min-percent` apply to each category's key-function list.

Inspect `summary.txt`, `summary.json`, `run.json`, and targeted `hotlap analyze` queries instead of dumping raw SVGs or logs into context. Summarize evidence rather than entire outputs. Compare equivalent workloads; percentage-point deltas do not prove elapsed-time improvements. Use native `perf`/Inferno or `scripts/check-native-parity` as an oracle for explicit parity checks and report mismatches.
