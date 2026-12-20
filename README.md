# Hot Lap

Hot Lap profiles applications on Linux and macOS using each host's native profiling tools, writes structured run artifacts, renders interactive flamegraph SVGs, and analyzes hotspots directly from the command line.

Hot Lap ships as one Rust crate with two executables:

- **`hotlap`** — profiles commands, running processes, or threads in any language (Rust, C, C++, Go, Python, services, and other native workloads), renders flamegraphs, analyzes SVGs, and exposes low-level `perf.data` / `xctrace` plumbing.
- **`cargo-hotlap`** (`cargo hotlap`) — Cargo subcommand that builds a selected Rust binary, example, test, or benchmark and profiles it with Hot Lap.

On Linux, Hot Lap parses, unwinds, symbolizes (in-process via Rust `addr2line`), and folds completed `perf.data` files directly and renders SVGs with built-in Inferno, avoiding the `perf script | inferno-collapse-perf | inferno-flamegraph` text pipeline.

## Installation

### From Git or a local checkout

Requires a Rust toolchain (edition 2024). Installs both `hotlap` and `cargo-hotlap`:

```sh
cargo install --git https://github.com/mjc/hotlap --locked
```

From a local checkout of this repository:

```sh
cargo install --path . --locked
```

### From crates.io

Once `0.1.0` is published to crates.io (see [GitHub Releases](https://github.com/mjc/hotlap/releases)), install both executables with:

```sh
cargo install hotlap --locked
```

### With Nix

The flake supports `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`:

```sh
nix run github:mjc/hotlap -- --help
```

From a local checkout:

```sh
nix build .#
nix run .# -- --help
```

Flake outputs:

- `packages.<system>.default` — builds `hotlap` and `cargo-hotlap`, including vendored Inferno SVG assets and license notices under `share/doc/hotlap`. Default symbolization stays in-process Rust and does not depend on GNU `addr2line`.
- `packages.<system>.hotlap-addr2line` — optional private GNU binutils 2.46 helper used only when `--symbolizer addr2line` is explicitly selected.
- `apps.<system>.default` and `apps.<system>.hotlap` — run the `hotlap` binary.

To add Hot Lap to a `devenv` project:

```yaml
# devenv.yaml
inputs:
  hotlap:
    url: github:mjc/hotlap
```

```nix
# devenv.nix
{ pkgs, inputs, ... }:
{
  packages = [ inputs.hotlap.packages.${pkgs.system}.default ];
}
```

For source-only consumption without evaluating the Hot Lap flake, set `flake: false` and pass Crane to `nix/hotlap.nix`:

```yaml
# devenv.yaml
inputs:
  hotlap:
    url: github:mjc/hotlap
    flake: false
  crane:
    url: github:ipetkov/crane
```

```nix
# devenv.nix
{ pkgs, inputs, ... }:
{
  packages = [
    (pkgs.callPackage "${inputs.hotlap}/nix/hotlap.nix" {
      crane = inputs.crane;
      src = inputs.hotlap;
    })
  ];
}
```

## Platform Prerequisites

Hot Lap does not install or configure host profilers. It checks tool availability before launching your workload and reports missing packages or permission errors up front.

### Linux

- **CPU (`cpu`)**: `perf` on `PATH` plus kernel permission for performance counters (typically configured via `/proc/sys/kernel/perf_event_paranoid` or `CAP_PERFMON`; do not assume `sudo` resolves a restricted container or host).
- **Memory / heap (`memory`, `heap`)**: `heaptrack` and `heaptrack_print` on `PATH` (or resolvable via `nix shell nixpkgs#heaptrack` when `nix` is installed).
- **Syscalls (`latency`, `syscalls`)**: `strace` on `PATH` with `ptrace` permission.
- **Off-CPU / async (`offcpu`, `async`)**: `perf` with scheduler tracepoint access (`perf sched record`), or `bpftrace` on `PATH` with eBPF tracepoint permissions.
- **Optional GNU symbolizer**: `hotlap-addr2line` (from `.#hotlap-addr2line`) if you pass `--symbolizer addr2line` instead of the default in-process `rust-addr2line`.

### macOS

- **CPU, syscalls, off-CPU, async (`cpu`, `latency`/`syscalls`, `offcpu`, `async`)**: Xcode with `xctrace` (configured with `xcode-select`) and recording permission. When invoking `xctrace`, Hot Lap unsets `DEVELOPER_DIR` so Nix shells that point `DEVELOPER_DIR` at an SDK-only store path still resolve the host's Xcode installation.
- **Memory / heap (`memory`, `heap`)**: Apple's `/usr/bin/leaks` and `/usr/bin/malloc_history`. The target executable must permit `DYLD_INSERT_LIBRARIES` and `MallocStackLoggingNoCompact` (not SIP-protected or Hardened Runtime without `com.apple.security.get-task-allow`), and `MallocStackLogging` must be unset in your environment.

Stack and symbol quality depend on debug information (for example `-g` in C/C++ or `debug = true` / `debug = 2` in Rust) and unwind metadata or frame pointers. Sampling profiles can miss very short or inlined work, and native process stacks do not provide managed-runtime method attribution.

## Quick Start

Record a CPU profile of a command into a dedicated output directory and inspect its self-time hotspots:

```sh
hotlap cpu --out hotlap-runs/cpu-demo -- ./your-program --some-argument
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg top --self
```

Profile a Rust binary target from a Cargo project directory:

```sh
cargo hotlap cpu --bin my-app --out hotlap-runs/cargo-demo -- --some-argument
```

When `--out` is omitted, Hot Lap writes to `hotlap-runs/latest`. Rerunning into an existing output directory removes prior Hot Lap-generated artifacts before recording so failed runs never leave stale results behind; unrelated files in the directory are preserved.

## Profiling Commands (`hotlap`)

Use either `hotlap profile --kind <kind>` or the equivalent top-level shorthand:

```sh
hotlap profile -- <command...>
hotlap profile --kind cpu -- <command...>
hotlap profile --kind memory -- <command...>
hotlap profile --kind heap -- <command...>
hotlap profile --kind offcpu -- <command...>
hotlap profile --kind latency -- <command...>
hotlap profile --kind syscalls -- <command...>
hotlap profile --kind async -- <command...>
```

Top-level shorthands:

```sh
hotlap cpu -- <command...>
hotlap memory -- <command...>
hotlap heap -- <command...>
hotlap offcpu -- <command...>
hotlap latency -- <command...>
hotlap syscalls -- <command...>
hotlap async -- <command...>
```

(`heap` is an alias for `memory`; `syscalls` is an alias for `latency`.)

### Attaching to a running process or threads

Process attachment is supported for **CPU** profiling on Linux and macOS. Pass `--pid` and `--duration-secs`:

```sh
hotlap cpu --pid 1234 --duration-secs 30 --out hotlap-runs/attach-cpu
hotlap analyze hotlap-runs/attach-cpu/flamegraph.svg top --self
```

Linux CPU profiling also supports targeting specific thread IDs (`--tid`, comma-separated) or every thread currently in `/proc/<pid>/task` (`--threads-of-pid`):

```sh
hotlap cpu --tid 1234,1235 --duration-secs 30 --out hotlap-runs/attach-tids
hotlap cpu --threads-of-pid 1234 --duration-secs 30 --out hotlap-runs/attach-threads
```

All other profile kinds (`memory`, `latency`, `offcpu`, `async`) launch a command and reject attach flags before starting.

### Profiling options

| Flag | Default | Scope / notes |
| --- | --- | --- |
| `--out <DIR>` | `hotlap-runs/latest` | Artifact output directory. |
| `--name <LABEL>` | unset | Optional run label saved in `run.json`. |
| `--json` | `false` | Prints the `run.json` manifest to stdout and captures workload stdout/stderr into log files. On error, prints `{"status":"failed","error":"..."}` to stdout and exits nonzero. |
| `--pid <PID>` | unset | Attach to a running PID (CPU only, Linux and macOS). |
| `--tid <TID>[,<TID>...]` | unset | Attach to specific thread IDs (CPU only, Linux). |
| `--threads-of-pid <PID>` | unset | Attach to all threads of a PID via `/proc` (CPU only, Linux). |
| `--duration-secs <SECS>` | `3600` | Bounds CPU attach runs (Linux and macOS) and Linux `bpftrace` off-CPU/async runs. Rejected on macOS launched commands; does not bound launched `perf`, `heaptrack`, `strace`, `perf sched`, or macOS heap workloads. |
| `--frequency <HZ>` | `997` | Sampling frequency in Hz (Linux `perf` only; rejected on macOS `xctrace`). |
| `--event <EVENT>` | `default` | `default`, `cpu-clock`, `task-clock`, or `cycles` (Linux `perf` only; rejected on macOS `xctrace`). |
| `--call-graph <MODE>` | `dwarf` | `dwarf` (passed as `dwarf,64000`) or `fp` (Linux `perf` only; rejected on macOS `xctrace`). |
| `--no-symbols` | symbols on | Skip symbol resolution while folding (Linux `perf` only; rejected on macOS `xctrace` CPU). |
| `--symbolizer <KIND>` | `rust-addr2line` | `rust-addr2line` (in-process Rust) or `addr2line` (optional `hotlap-addr2line` helper). Linux `perf` only; rejected on macOS `xctrace`. |
| `--offcpu-method <METHOD>` | auto | `perf-sched` or `bpftrace` (Linux `offcpu` and `async` only; rejected on macOS and other kinds). |

## Cargo Wrapper (`cargo hotlap`)

`cargo hotlap` mirrors `cargo-flamegraph` target selection and builds the target before profiling it. It supports `cpu`, `memory` (`heap`), `offcpu`, `latency` (`syscalls`), `async`, and `--version` / `-V`:

```sh
cargo hotlap cpu -- --tui
cargo hotlap --profile profiling cpu -- --tui
cargo hotlap memory --example demo --out hotlap-runs/demo-heap -- --serve
cargo hotlap --version
```

Build and target selection details:

- **Default build profile**: builds with `--release` for binaries, examples, and tests (or `cargo bench --no-run` for `--bench` / `--unit-bench`), unless `--dev` or `--profile <NAME>` is specified.
- **Debug info**: if a non-dev target is built without debuginfo, `cargo hotlap` warns and suggests enabling `debug = true` in `[profile.release]` (or `[profile.bench]`) or setting `CARGO_PROFILE_RELEASE_DEBUG=true`.
- **Custom profiles**: `--profile profiling` requires a `[profile.profiling]` table in your `Cargo.toml`, for example:

  ```toml
  [profile.profiling]
  inherits = "release"
  debug = 2
  strip = false
  ```

- **Target flags**: `-p`/`--package`, `--bin`, `--example`, `--test`, `--unit-test [NAME]`, `--unit-test-kind <bin|lib>`, `--unit-bench [NAME]`, `--bench`, `--manifest-path`, `-f`/`--features`, `--no-default-features`, `--target`, `--dev`, `--release`, and `--profile` can be placed either before or after the profile kind subcommand.
- **Hot Lap flags**: supports `--out`, `--name`, `--json`, `--no-symbols`, `--symbolizer`, `--frequency`, `--event`, `--call-graph`, and `--offcpu-method`. Arguments after `--` are passed to the built executable (`--unit-bench` also passes `--bench`).
- `cargo hotlap` always builds and launches a Cargo target; use `hotlap cpu --pid ...` to attach to an already-running process.

## Platform Support and Limitations

| Profile kind | Linux | macOS | Attach | Primary artifacts |
| --- | --- | --- | --- | --- |
| `cpu` | `perf` (direct fold + built-in SVG) | `xctrace` (`CPU Profiler`) | Linux: `--pid`, `--tid`, `--threads-of-pid`; macOS: `--pid` | `stacks.folded`, `flamegraph.svg`, `summary.{txt,json}` |
| `memory` (`heap`) | `heaptrack` + `heaptrack_print` | `leaks` + `malloc_history` | Command only | `summary.{txt,json}`, raw heap capture |
| `latency` (`syscalls`) | `strace` | `xctrace` (`System Trace`, `syscall`) | Command only | `summary.{txt,json}`, raw trace |
| `offcpu` | `perf sched` (auto first), else `bpftrace` | `xctrace` (`System Trace`, `thread-state` + `context-switch-sample`) | Command only | `summary.{txt,json}`; `stacks.folded` + `flamegraph.svg` on `bpftrace` and macOS (when blocked stacks exist) |
| `async` | Same as `offcpu` | Same as `offcpu` | Command only | Same as `offcpu` |

### Platform-specific notes

- **Linux CPU (`perf`)**:
  - `summary.txt`, `summary.json`, and `plumbing parse perf summary` report `PERF_RECORD_LOST` payloads, non-BPF `PERF_RECORD_LOST_SAMPLES` payloads, and BPF dropped-sample payloads as three separate counters. These kernel channels can overlap; do not sum or deduplicate them as unique physical losses.
  - Default CPU profile summaries stream metadata with bounded read windows so memory scales with distinct threads, CPUs, and sparse one-second buckets rather than sample count.
- **macOS CPU (`xctrace`)**:
  - `run.json` records the `xctrace` template and native weight unit under `measurement`. `CPU Profiler` reports weights in `cycles`; `Time Profiler` exports use `nanoseconds`; legacy fractional weights fall back to sample counts. Compare flamegraphs with matching units.
  - Launched workload exit status is recovered from `xctrace` TOC metadata (`return-exit-status`) and propagated by Hot Lap.
  - Overriding Linux `perf` controls (`--frequency`, `--event`, `--call-graph`, `--no-symbols`, `--symbolizer`) or passing `--duration-secs` on a launched command fails explicitly because the selected `xctrace` template controls recording.
- **Linux memory (`heaptrack`)**:
  - Byte totals in `summary.json` reflect `heaptrack_print`'s rounded decimal display units rather than exact raw byte counts.
- **macOS memory (`leaks` + `malloc_history`)**:
  - Launches the workload with `DYLD_INSERT_LIBRARIES=/usr/lib/libLeaksAtExit.dylib` and `MallocStackLoggingNoCompact=1`, captures a `--noContent --fullStackHistory` memgraph when the process stops at normal exit, parses `malloc_history -allEvents -noContent`, and scans the memgraph with `leaks --noContent -q`.
  - Reports total allocations, peak live heap bytes (excluding VM regions), process-wide immediately adjacent `ALLOC`/`FREE` temporary allocations (matching `heaptrack` semantics, including runtime/library activity), and leaked bytes (using Apple's block sizes, which can exceed requested sizes).
  - Propagates the workload's exit status (including nonzero normal exits while preserving the memgraph). Workloads terminated by a signal before reaching at-exit capture produce no memgraph.
  - `MallocStackLogging` must be unset so compaction does not discard adjacent allocation/free pairs. Full uncompacted logs can use substantial disk and memory. Although `--noContent` omits allocation payloads, artifacts can still contain symbol names and file paths.
- **Linux off-CPU / async (`perf sched` vs `bpftrace`)**:
  - Automatic mode runs a brief disposable capability probe for `perf sched record` first, then falls back to probing `bpftrace` (`tracepoint:sched:sched_switch` with `kstack(perf)`) before launching your workload. Post-launch failures are reported without retrying the workload.
  - `perf sched` reports per-thread scheduler wait, scheduling delay, and on-CPU run times in milliseconds (no folded stacks or SVG).
  - `bpftrace` captures kernel stacks at switch-out, charges off-CPU nanoseconds on resume, renders `stacks.folded` and `flamegraph.svg`, and stops when the workload exits or `--duration-secs` elapses.
- **macOS off-CPU / async (`xctrace` System Trace)**:
  - Reports per-thread nanoseconds in `blocked`, `runnable`, `preempted`, `running`, and `interrupted` states. Charged blocked time excludes initial launch suspension at trace time zero. Multi-thread waits can overlap in wall time.
  - Joins `context-switch-sample` user-space switch-out frames (kernel frames are not included by System Trace) into `stacks.folded` and `flamegraph.svg` when blocked stacks are observed.
  - `async` measures OS worker threads and does not attribute waits to individual async tasks or futures.

## Outputs and Manifest

Every profile run creates a directory containing:

- `run.json` — manifest recording `name`, `command`, `cwd`, `profile_kind`, `requested_backend`, `actual_backend`, `fallback_reason`, `platform`, timestamps, `exit_status`, `requested_controls`, native `measurement` metadata (when applicable), `record_target`, `duration_secs`, `tool_versions`, `artifacts`, and `diagnostics`.
- `command.txt`, `stdout.log`, `stderr.log`, `tool-errors.log`.
- `summary.txt` and `summary.json` — human-readable and structured summaries for the recorded profile kind (CPU thread/timeline/loss metrics, heap allocation/peak/leak totals, syscall latency rankings, or off-CPU scheduler/wait breakdowns).
- Raw recorder artifacts (`profile.raw.*`), plus `xctrace-target.pid` (launched macOS `xctrace` runs) or `offcpu-target.pid` (Linux `perf sched` runs).
- `stacks.folded` and `flamegraph.svg` for CPU profiles and stack-attributed off-CPU/async runs.

Pass `--json` to any profiling command to print the `run.json` manifest on stdout. If profiling fails, `--json` writes `{"status": "failed", "error": "..."}` to stdout and exits nonzero.

## Flamegraph Analysis (`hotlap analyze`)

Inspect Inferno flamegraph SVGs from the terminal without opening a browser:

```sh
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg --json --limit 10 --min-percent 1
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg top --self --limit 30
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg search planner
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg syscalls
hotlap analyze hotlap-runs/cpu-demo/flamegraph.svg summary
hotlap analyze before.svg diff after.svg --self
```

Behavior and flags:

- Parses Inferno's exact `fg:x`/`fg:w` sample ranges (rejects SVGs without exact Inferno sample geometry) and supports normal, inverted, and differential SVGs.
- Unions recursive or repeated function frames so inclusive percentages do not double-count. Inclusive rows overlap; category rows partition 100% of samples.
- `--self` measures the deepest visible frame (frames omitted by SVG minimum-width rendering thresholds cannot be recovered). Counts are raw SVG sample weights even when titles display scaled units.
- Global options (`--json`, `--limit` default `10`, `--min-percent`, `--categories`) work before or after the mode subcommand.
- Default `--min-percent`: `1` for full reports, `top`, and `syscalls`; `0` for `search`; `0.01` for `diff`.
- `search` performs case-insensitive substring matching and accepts `--self`.
- `diff` reports percentage-point deltas between two SVGs (`--self` supported). Compare equivalent workloads; coverage share shifts are not elapsed-time speedups.
- `--categories <rules.json>` customizes categories in full reports and `summary`. Rules are ordered case-insensitive substring matches where the first match wins before falling back to built-in categories:

  ```json
  [
    {"name": "Writer", "contains": ["build::writer", "copy_from_archive"]},
    {"name": "Archive", "contains": ["r7z", "zstd", "libarchive"]},
    {"name": "SQLite", "contains": ["sqlite", "diesel"]}
  ]
  ```

  Category totals always cover all samples regardless of `--limit` or `--min-percent`; those filters apply per category to its listed top inclusive functions.

## Plumbing Commands (`hotlap plumbing`)

Process existing `perf.data` recordings, exported `xctrace` XML, saved artifact directories, or flamegraph SVGs directly:

```sh
hotlap plumbing fold <perf.data>
hotlap plumbing flamegraph <perf.data> -o cpu.svg
hotlap plumbing perf-script <perf.data>
hotlap plumbing summarize <artifact-dir>
hotlap plumbing parse perf summary <perf.data>
hotlap plumbing parse flamegraph summary <flamegraph.svg>
hotlap plumbing parse flamegraph top <flamegraph.svg>
hotlap plumbing parse flamegraph search <flamegraph.svg> <pattern>
hotlap plumbing parse flamegraph syscalls <flamegraph.svg>
hotlap plumbing parse flamegraph diff <before.svg> <after.svg>
```

Useful plumbing options:

- `fold`, `flamegraph`, and `perf-script` enable symbols and DWARF inline frames by default; pass `--no-symbols`, `--no-inline`, or `--symbolizer rust-addr2line|addr2line` to override. `flamegraph` defaults to `-o flamegraph.svg` and `--title "CPU profile"`.
- `summarize` reads `summary.txt` (or `summary.json` with `--json`) from an artifact directory, falling back to `stacks.folded` or `profile.raw.perf.data` if needed.
- `parse perf summary` (`--json`, `--limit` default `30`) reports total/weighted samples, separate loss counters, threads, top leaf IPs, top edges, and one-second activity buckets under `profile` (distinguishing recorded sample span from wall time and explicitly reporting untimed samples).
- Keep completed `perf.data` inputs unchanged until processing finishes; concurrent writes or truncation are not guarded. Folded per-stack counts wrap modulo 2^64 (matching Inferno), while profile summary totals saturate.

### Replaying `xctrace` XML without Xcode

Replay exported `xctrace` CPU XML on any host (Linux or macOS) by supplying the target PID (`xctrace-target.pid` for launched runs, or `command.txt` for attach runs):

```sh
hotlap plumbing fold --xctrace-pid 1234 profile.raw.xctrace.xml
hotlap plumbing flamegraph --xctrace-pid 1234 profile.raw.xctrace.xml -o xctrace-cpu.svg
```

## Development

Enter the repository development shell and run the full test suite:

```sh
devenv shell
cargo nextest run
```

Benchmarks and parity checks:

```sh
scripts/hotlap-bench [<perf.data>] [--perf-script <perf.script>] [--export-perf-script <out>] [--symbols] [--inline|--no-inline]
scripts/check-native-parity
bash scripts/check-heaptrack-parity <artifact-dir> [<evidence-dir>]
scripts/verify-release-package prepare
```

Development environment notes:

- **Pre-commit hook** (`.githooks/pre-commit`, installed on entering `devenv shell`): runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings -W clippy::pedantic ...`, `cargo nextest run`, `scripts/check-native-parity`, and `nix flake check --no-build`.
- **macOS `devenv`**: uses `llvmPackages_23.clang` (`CC`/`CXX`/`PATH`) to avoid a `nixpkgs` Clang 21.1.8 compiler-rt dyld deadlock/SIGSEGV on macOS 27.3, provides an `xctrace` wrapper that restores Xcode's `DEVELOPER_DIR` for profiling while keeping Nix's SDK for compilation, and sets `PYRO_GNU_ORACLE` to an independent GNU `addr2line` built with x86-64 and aarch64 ELF targets.
- **Native parity gate (`scripts/check-native-parity`)**:
  - On Linux (`scripts/check-perf-parity`), compiles and records fresh DWARF and frame-pointer workloads under `target` (or checks `PERF_PARITY_DATA` if set) and requires exact parity against native `perf script`, Inferno folded stacks, and rendered SVGs across both symbolizers and `--inline` / `--no-inline` modes. Requires `cc`, `objcopy`, `addr2line`, `hotlap-addr2line`, `perf`, and `inferno-*` on `PATH` (all supplied by `devenv shell`).
  - On Darwin, runs `scripts/check-xctrace-parity` (records a fresh `CPU Profiler` trace and compares target-PID rows, leaf symbols, raw weights, and units against an independent `xctrace export` + `xsltproc` XSLT oracle; set `XCTRACE_PARITY_OUT` to retain evidence) and `scripts/check-macos-heap-parity` (records a fresh `memory` run and compares against an independent `malloc_history` / `leaks` re-export; set `MACOS_HEAP_PARITY_OUT` to retain evidence).
- **ELF unwinding and optional GNU helper**: x86-64 ELF unwinding uses Gimli with an evaluator aligned to `perf`'s `libdw` / `elfutils 0.195` register and fallback rules, while Mach-O unwinding uses Framehop. The optional `--symbolizer addr2line` backend invokes `hotlap-addr2line` and passes selected primary object bytes over an inherited descriptor (sealed `memfd` on Linux, unlinked read-only backing on Darwin); see [vendor/binutils-provider/README.md](vendor/binutils-provider/README.md) for the provider contract and provenance.

## License

Hot Lap is dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.

Third-party and vendored components retain their own licenses and notices; see the vendored license files and [vendor/binutils-provider/licenses/upstream-notices.txt](vendor/binutils-provider/licenses/upstream-notices.txt). The Nix package installs project and vendored Rust license notices under `share/doc/hotlap`, and the optional `.#hotlap-addr2line` package installs GNU notices under `share/doc/hotlap-addr2line`.
