# Changelog

All notable changes to `hotlap` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

For changes specific to the companion Tokio instrumentation crate, see [crates/hotlap-tokio/CHANGELOG.md](https://github.com/mjc/hotlap/blob/main/crates/hotlap-tokio/CHANGELOG.md).

## [0.3.0] - Unreleased

### Breaking & Behavior Changes

- **Companion `hotlap-tokio` `0.3.0` (`RuntimeMetricsSnapshot`)**: Added public `runtime_id` and `runtime_name` fields to `RuntimeMetricsSnapshot` (schema-v1 JSONL remains backwards-compatible with optional fields). Struct-literal callers must supply those fields. See [crates/hotlap-tokio/CHANGELOG.md](https://github.com/mjc/hotlap/blob/main/crates/hotlap-tokio/CHANGELOG.md).
- **Toolchain & dependency upgrades**: Raised Rust toolchain and `rust-version` (MSRV) to `1.101`, upgraded `smallvec` to `2.0.0`, `quick-xml` to `0.43`, refreshed `Cargo.lock` dependencies (including `cargo-platform 0.3.5`, `tokio 1.55.1`, `flate2 1.2.0`), and updated `nixpkgs` (`binutils 2.46.1`) and `rust-overlay`.

### Added

- **Multi-runtime Tokio metrics reporting**: Grouped `HOTLAP_RUNTIME_METRICS_LOG` snapshots by `runtime_id` (keeping legacy untagged lines separate) so `worker: 0` never collides across sharded `current_thread` and multi-thread runtimes. Added `PerRuntimeMetricsSummary` and `runtimes` on `RuntimeMetricsSummary` (omitted when a log contains only legacy untagged lines), per-runtime observations in text output, and terminal escaping for runtime labels.
- **`hotlap-tokio` `runtime-hooks-if-unstable` feature**: Lets downstream crates run `--all-features` checks on stable Rust without `--cfg tokio_unstable` while enabling `TaskStitchRecorder::install` automatically whenever `--cfg tokio_unstable` is set. Strict `--features runtime-hooks` without `tokio_unstable` continues to fail fast.
- **Linux PID attach for `hotlap memory` (`heaptrack`)**: Drives `heaptrack_env`, `heaptrack_interpret`, `zstd`/`gzip`, and `gdb` directly with private keepalive FIFOs, `/proc/<pid>` start-tick and UID checks, bounded `--duration-secs` / signal finalization with clean EOF flushing, and `Partial` attach-window coverage.
- **BEAM (Erlang/Elixir) profiling foundation and `hotlap_beam` sidecar**:
  - Added cookie-safe BEAM process detection and redaction, MFA symbol normalization, `+JPperf` / `perf-<pid>.map` / jitdump folding into `perf`, ERTS memory/refc-binary/GC helpers, `tprof`/`lcnt` parsers, `hotlap analyze <path> callers <pattern>`, and collector-clarity notes.
  - Added the opt-in, zero-dep `crates/hotlap-beam/src/hotlap_beam.erl` sidecar exporter (with optional `refc_binary_holders`) and `hotlap plumbing parse beam summary` emitting unified multi-lane flamegraphs (`stacks.folded`, `stacks.tasks.busy.folded`, `stacks.tasks.scheduled.folded`), summaries, and validated `capture.json`.
  - Added a deterministic Rust BEAM control workload (`examples/beam_control_matrix.rs`) and fixtures.

### Fixed

- **macOS `xctrace` `Idle` thread state**: Handled `Idle` as `ThreadIntervalState::Idle` (`excluded_idle` / `idle_ns`) instead of aborting on traces containing idle intervals (for example BEAM runs).
- **BEAM heap capture lifecycle**: Reported wrapper (`erl`/`mix`) `exec` limitations clearly on Linux `heaptrack` and macOS `leaks`, and published verified `profile.raw.heaptrack-target.pid` evidence when available.
- **Linux `perf` / Cargo test isolation**: Isolated `CARGO_HOME` in `.cargo/config.toml` precedence tests and linked generated `perf` parity workloads with BFD linker to avoid `perf` `libdwfl` base-offset mismatches.

## [0.2.0] - 2026-12-21

### Breaking & Behavior Changes

- **Folded-stack-first `hotlap analyze`**: `hotlap analyze` now reads recorded `stacks*.folded` artifacts in run directories and standalone folded stack files directly without parsing or rendering SVGs. When declared source stacks are missing, empty, or malformed, analysis returns an error instead of silently falling back to `flamegraph.svg`. Legacy SVG input remains supported with explicit fidelity warnings and disabled capability flags.
- **Incompatible diff rejection**: `hotlap analyze ... diff` rejects comparisons across explicitly incompatible units, measurement quantities, or scopes, and requires comparing the same `--lane` across multi-lane captures.
- **Single-source binding for `hotlap plumbing summarize`**: Text and JSON summary output stay bound to the same artifact source. Legacy `summary.txt` and `summary.json` are only preferred when both exist together; otherwise `capture.json` is preferred when present so text and JSON report identical denominators.
- **Earlier pre-build and pre-launch validation**: Unsupported backend flags, attach targets, endpoints, and platform/mode combinations now fail before running `cargo metadata`, running `cargo build`, or modifying an existing `--out` directory, naming the platform, backend, rejected flag, and remedy.
- **Estimated custom thresholds on HSTL summary snapshots**: When a custom `--threshold-ns` straddles a non-zero histogram bucket in an `HSTL` v2 summary snapshot, `StitchLogSummary` sets `long_polls_estimated: true` (omitted from JSON when `false`), records a warning, and labels text output as `long_polls (estimated): ...` rather than presenting bucket sums as exact counts.
- **Strict Clippy pedantic compliance**: Removed repo-wide Clippy pedantic allows from `Cargo.toml`, CI, and `.githooks/pre-commit`, and resolved remaining pedantic diagnostics across the workspace.

### Added

- **Native `hstl` async backend and stable-first Tokio profiling**:
  - Registered `HstlBackend` unconditionally (`--async-backend hstl`, `BackendName::Hstl`) in default builds with no `console-subscriber` or `--cfg tokio_unstable` requirement, while keeping `--async-backend auto` falling back to OS worker threads for uninstrumented applications.
  - Added `--with-os-threads` dual capture support for `hstl`, combining OS worker-thread capture (`xctrace` on macOS, `bpftrace` on Linux) with `profile.raw.task-stitch.hstl` and stitching task labels into `stacks.stitched.folded` and the `stitched_os_threads` lane on macOS.
  - Added the `HOTLAP_RUNTIME_METRICS_LOG` JSONL sidecar reader and summarizer (`profile.raw.runtime-metrics.jsonl`), reporting per-worker busy-time utilization (`Option<f64>`, omitted/null when unavailable), park deltas, alive-task and global-queue peaks, and factual imbalance and queue observations.
  - Added machine-readable `async_scope` metadata (`runtime`, `instrumentation`, `coverage`, `tokio_unstable`, and `capabilities`) driven by `HSTL` v2 header provenance flags and emitted into `summary.json`, `summary.txt`, and capture diagnostics.
  - Added standalone `hstl` pre-launch rejection for `--duration-secs` (pointing to `--with-os-threads` when a capture duration bound is needed).
  - Added opt-in `cargo hotlap async --runtime-hooks` to append `--cfg tokio_unstable` while preserving existing `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, or `.cargo/config.toml` flags and isolating builds under `<target_dir>/hotlap-runtime-hooks` (unless `CARGO_TARGET_DIR` is set).
- **Companion `hotlap-tokio` crate (`0.2.0`)**:
  - Added `crates/hotlap-tokio` (`tokio >= 1.49.0`) with explicit features (`default = ["runtime-metrics"]`, optional `tracing`, optional `runtime-hooks`), stable `TaskStitchRecorder::instrument` / `spawn` / `InstrumentedFuture` on `HSTL` v2 lock-free per-thread rings, stable `RuntimeMetricsRecorder` / `RuntimeMetricsGuard`, optional static-metadata `HotlapTracingLayer`, optional `runtime-hooks`, and zero-disk `HOTLAP_STITCH_MODE=summary` snapshots. See [crates/hotlap-tokio/CHANGELOG.md](https://github.com/mjc/hotlap/blob/main/crates/hotlap-tokio/CHANGELOG.md).
- **Optional `tokio-console` async profiling (`--features tokio-console`) and multi-lane flamegraphs**:
  - Added a multi-backend `AsyncCollector` registry with `--async-backend` (`auto`, `os-threads`, `hstl`, `tokio-console`), `--async-endpoint` / `--tokio-console-addr` (TCP and Unix domain socket attach), and `--with-os-threads` dual captures.
  - Added scoped task folded stacks (`stacks.tasks.busy.folded`, `stacks.tasks.scheduled.folded`), multi-lane interactive `flamegraph.svg` rendering (`stitched_os_threads`, `os_threads`, `tasks_busy`, `tasks_scheduled`), and `--lane` selection in `hotlap analyze`.
  - Added `dual_completion` reporting in `run.json` to keep workload exit status separate from task-collector status, plus `reliable_scheduled_ns`, `unreliable_scheduled_tasks`, and `unreliable_scheduled_ns` aggregates separating `block_on` root idle time from executor queue delay.
- **Versioned multi-collector `capture.json` (schema v1)**:
  - Emitted validated `capture.json` records across live profiling backends (`linux_perf`, `macos_xctrace`, `offcpu`, `strace`, `heaptrack`, `macos_heap`, `hstl`, `tokio_console`, async fallback, and dual async merges) capturing per-series quantity, unit, method, source, window, clock domain, process lifetime, execution unit, stack metadata, uncertainty, coverage, and observations.
  - Added checked `CaptureRecord::try_sum_series` and lossless `RunManifest` deserialization and conversion.
- **Direct folded-stack analysis IR (`ProfileAnalysis`, schema v1)**:
  - Preserves exact `u64` weights, non-overlapping leaf self counts, collapsed-inclusive and `u128` raw-depth inclusive accounting, recursion metrics, explicit unit/quantity/basis/scope/event metadata, capability flags, and deterministic ordering.
- **HSTL plumbing CLI and bounded-memory stitch analyzer**:
  - Added `hotlap plumbing parse hstl summary <file>` (alias `stitch`) with `--json`, `--limit`, and repeatable/comma-delimited `--threshold-ns` (defaulting to 1 ms, 5 ms, and 10 ms), and extended `hotlap plumbing summarize` to summarize standalone `.hstl`/`.jsonl` files and stitch-only artifact directories.
  - Upgraded `task_stitch` streaming analysis to decode `HSTL` v2 16-byte chunks and `TAG_SUMMARY_SNAPSHOT` records (retaining `HSTL` v1 and legacy JSONL support) with mid-chunk truncation tolerance, bounded `DurationSketch` histograms (`512`-sample exact spill threshold), and a `16 B`-per-poll blocked `TaskStitchIndex`.
- **CLI usability and structured error contracts**:
  - Added structured JSON error envelopes (`status`, `error`, `reason`, `stage`, `exit_code`) for CLI parse, Cargo, preflight, capture, analysis, and plumbing errors.
  - Added path-named file read errors, non-JSON stderr completion summaries with a runnable `Next:` command, `error:` / `hint:` stderr diagnostics, empty-state notices for `top`, `search`, `syscalls`, and `diff` text reports, and expanded help text and examples across `hotlap` and `cargo hotlap`.

### Fixed

- **Linux `perf.data` DWARF unwinding on `mold` and `lld` binaries**: Matched ELF `ET_DYN` unwind mappings to covering `PT_LOAD` segments using file overlap and `PF_X`/`PROT_EXEC`, preferring exact `p_offset == pgoff` for whole-object mappings without `prot` metadata so `.eh_frame` FDE lookups stay aligned on tightly packed binaries.
- **Linux `[bpf]` kernel symbol resolution**: Wired `PERF_RECORD_KSYMBOL` register/unregister records into `MmapTable` and `FoldRecord`, added `/proc/kallsyms` `[bpf]` fallback when recorded kernel build-IDs match `/sys/kernel/notes`, and preserved `[bpf]` rows in a dedicated `NativeOrdinary.bpf` index when finalizing ordinary kernel maps.
- **Async capture lifecycle, endpoint ownership, and validation**: Verified exact TCP 4-tuple endpoint ownership off runtime threads, stopped peer recorders on dual-capture failure, preserved startup Ctrl-C and PTY interrupts, parsed multiline `.cargo/config.toml` `rustflags` arrays, and closed Linux/macOS pre-build and attach validation gaps (`--duration-secs 0`, `--no-symbols`, `--tokio-console-addr` combined with `--offcpu-method`, and attach ID checks).
- **Crate packaging**: Excluded `examples/flamegraph-design/**` from the published `hotlap` package and aligned `0.2.0` versions across Cargo, Nix, and CI.

## [0.1.0] - 2026-12-20

Initial release ([`v0.1.0`](https://github.com/mjc/hotlap/releases/tag/v0.1.0)):

- `hotlap` and `cargo-hotlap` executables for native Linux (`perf`, `heaptrack`, `strace`, `perf sched`/`bpftrace`) and macOS (`xctrace`, `leaks`/`malloc_history`) CPU, memory, syscall, off-CPU, and OS-thread async profiling.
- Direct single-threaded Linux `perf.data` folding and DWARF inline symbolization (`rust-addr2line` default, optional `hotlap-addr2line` helper), built-in flamegraph SVG rendering, and `hotlap analyze` / `hotlap plumbing` offline workflows.

[0.2.0]: https://github.com/mjc/hotlap/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/mjc/hotlap/releases/tag/v0.1.0
