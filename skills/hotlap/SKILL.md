---
name: hotlap
description: Use Hotlap for CPU, allocation, off-CPU and syscall profiling, perf.data folding, flamegraphs, hotspot analysis and profile comparisons.
---

# Hotlap

Prefer Hotlap for these workflows. Use the installed CLI or this checkout's devenv workflow. Consult subcommand `--help` for additional options.

## Capture

```sh
hotlap cpu --out artifacts/cpu -- COMMAND ARGS
hotlap memory --out artifacts/heap -- COMMAND ARGS
hotlap offcpu --out artifacts/offcpu -- COMMAND ARGS
hotlap latency --out artifacts/syscalls -- COMMAND ARGS
hotlap cpu --pid PID --duration-secs 120 --out artifacts/attach
cargo hotlap --profile profiling cpu -- ARGS
```

Linux backends: perf, heaptrack, perf sched, strace respectively. macOS uses xctrace CPU Profiler for commands and PID attachment, System Trace for syscall and worker waits, and leaks with malloc_history for heap capture. Leave MallocStackLogging unset. Compare CPU graphs with matching weight units. Cargo's `profiling` profile must exist; use optimized builds with debug symbols. `--duration-secs` bounds CPU attachment, not launched commands. Bound long workloads themselves. Keep artifacts in the project, not `/tmp`; time the profiled run instead of repeating it solely for timing.

## Existing Data

```sh
hotlap plumbing fold INPUT.perf.data > stacks.folded
hotlap plumbing flamegraph INPUT.perf.data -o flamegraph.svg
hotlap plumbing perf-script INPUT.perf.data > perf.script
hotlap plumbing parse perf summary INPUT.perf.data --limit 10
hotlap plumbing summarize ARTIFACT_DIR
```

Use direct folding/rendering instead of `perf script | inferno-collapse-perf | inferno-flamegraph`; export text only when needed. Symbols and inline frames default on (`--no-symbols`, `--no-inline` disable them). Keep recordings unchanged during processing.

Perf summaries expose `PERF_RECORD_LOST`, non-BPF `PERF_RECORD_LOST_SAMPLES`,
and BPF dropped-sample payloads separately. These counters may overlap; never
sum or deduplicate them as unique physical loss without source evidence.

## Analyze Without Loading SVG

Start with `hotlap analyze FILE.svg` for inclusive/self hotspots, exclusive categories and syscalls. Counts use exact Inferno ranges; self means deepest visible frames.

Append a mode for focused output:

```text
top [--self]
search PATTERN [--self]
syscalls
summary
diff AFTER.svg [--self]
```

Shared flags: `--json`, `--limit N`, `--min-percent P`, `--categories RULES.json`. Rules are ordered, case-insensitive substring matches: `[{"name":"SQLite","contains":["sqlite","diesel"]}]`; first match wins, then built-in fallback. Category totals stay complete; key-function lists use the row limits.

Search relevant symbols instead of dumping SVG/logs into context. Summarize evidence, not entire output. Compare equivalent workloads; percentage changes do not prove elapsed-time improvement. Use native perf/Inferno as an oracle for explicit parity checks; report mismatches.
