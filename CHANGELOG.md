# Changelog

All notable changes to `hotlap` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

For changes specific to the companion Tokio instrumentation crate, see [crates/hotlap-tokio/CHANGELOG.md](https://github.com/mjc/hotlap/blob/main/crates/hotlap-tokio/CHANGELOG.md).

## [0.2.1] - Unreleased

### Changed

- **Redesigned single- and multi-lane SVG flamegraphs**:
  - Split styling/themes, geometry/label layout, and viewer scripts into `src/flamegraph/{style,layout,viewer}.rs` wired into `src/flamegraph/render.rs`, with light and dark theme CSS (`prefers-color-scheme: dark` plus `.dark`/`.light` overrides and a sun/moon toggle), 24px rounded rows (`22.5` height, up to `3px` radius and `1.3px` gap), deterministic warm/cool palettes with adjacent-sibling collision avoidance, vertical dashed gridlines, and axis ticks.
  - Matched the two-row chrome: `Hot Lap | Flame graph` brand bar, 26px heading and subtitle, wide `Search frames` box with magnifier icon and `/` keycap, inline frame/lane count, always-visible dimmed `Reset zoom` control, 53px status card pre-populated with the dominant frame and `<tspan>`-spaced `Inclusive`/`Self` counts, and keyboard shortcut keycaps (`←`, `→`, `Enter`, `Esc`). Multi-lane SVGs add accent lane icons, 2px dividers, independent `Reset lane` buttons, and per-lane status cards.
  - Computed exact exclusive (`self`) weights before `min_width` display pruning (`data-self` and `aria-label`), truncated labels with a single ellipsis (`…`) while preserving `task <id>` suffixes when tight, and kept `fg:x`/`fg:w`/`total_samples` contracts, differential colors, inverted layout, and placeholder markers intact.
  - Updated macOS `xctrace` captures to emit descriptive flamegraph titles (for example, `CPU profile · du`, `Off-CPU time · ...`, `OS worker threads · ...`).

### Added

- **Companion `flamegraph.html` wrapper**: Emitted a sibling `flamegraph.html` wrapper embedding the SVG via `<object type="image/svg+xml">` with matching light/dark background, percent-encoded href, and XML-escaped title, tracked in `ArtifactLayout::prepare` and `macos_xctrace` artifact output.

### Fixed

- **Flamegraph viewer zooming and cross-browser safety**: Renamed global `frames` to `frameNodes` to avoid shadowing `window.frames`, added an `initialized` guard with `DOMContentLoaded`/`readyState` fallback and a `getAttributeNS` fallback for `fg:x`/`fg:w`, preserved the search button chrome during updates, and created `<text>` labels dynamically when zooming expands previously unlabeled narrow bars.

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

[0.2.1]: https://github.com/mjc/hotlap/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/mjc/hotlap/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/mjc/hotlap/releases/tag/v0.1.0
