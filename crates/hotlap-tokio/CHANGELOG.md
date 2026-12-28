# Changelog

All notable changes to `hotlap-tokio` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] - Unreleased

### Breaking Changes

- **`RuntimeMetricsSnapshot` fields**: Added `pub runtime_id: Option<String>` and `pub runtime_name: Option<String>` (`RuntimeMetricsSnapshot` is not `#[non_exhaustive]`). JSONL output remains `schema_version: 1` and omits both keys when `None`.
- **MSRV bump**: Raised `rust-version` from `1.91` to `1.101` to match `hotlap` and CI.

### Added

- **Multi-runtime `RuntimeMetricsRecorder`**: One recorder now monitors multiple `current_thread` and multi-thread Tokio runtimes on a single shared `hotlap-rt-metrics` OS thread (`Mutex` + `Condvar`, restartable after the last guard exits) instead of rejecting a second runtime with `InvalidInput`.
- **Named runtime snapshots and samplers**: Added `capture_named_snapshot`, `record_named_snapshot`, and `spawn_named_sampler`, with JSON string escaping for `runtime_name`.
- **`runtime-hooks-if-unstable` Cargo feature**: Enables `TaskStitchRecorder::install` automatically when compiled with `--cfg tokio_unstable`, while compiling cleanly on stable Rust without `RUSTFLAGS` so downstream crates can run `--all-features` CI. Strict `--features runtime-hooks` without `--cfg tokio_unstable` still triggers `compile_error!`.

### Fixed

- **Sampler retirement race**: Tagged each shared sampler thread with a generation bumped on retirement so a retiring guard never waits on a newly registered runtime.
- **Overflowing sampler intervals**: Used `checked_add` for `Instant` deadlines so `Duration::MAX` returns `io::ErrorKind::InvalidInput` instead of panicking (and drops entries that overflow later in the loop rather than busy-looping).
- **In-flight synchronization on guard completion**: Guard `finish()` / `Drop` waits for any in-flight sample of its token before writing the final snapshot and flushing.

## [0.2.0] - 2026-12-21

Initial self-contained release of `hotlap-tokio` (MSRV Rust 1.91, `edition = "2024"`).

### Added

- **Explicit Cargo feature flags**:
  - `default = ["runtime-metrics"]` — works on stable Rust with zero `RUSTFLAGS` and no `--cfg tokio_unstable`.
  - `runtime-metrics` — enables `RuntimeMetricsRecorder`, `RuntimeMetricsGuard`, `RuntimeMetricsSnapshot`, `WorkerMetricsSnapshot`, and `TaskStitchRecorder::spawn` (`tokio >= 1.49.0`).
  - `tracing` — enables `HotlapTracingLayer`, `layer`, and `layer_from_env`.
  - `runtime-hooks` — enables `TaskStitchRecorder::install` and optional lifecycle records; triggers a `compile_error!` when enabled without `--cfg tokio_unstable`.
  - Scoped `libc` to `[target.'cfg(unix)'.dependencies]`; the core `HSTL` v2 recorder and `TaskStitchRecorder::instrument` compile with `default-features = false` and no Tokio dependency.
- **Stable `HSTL` v2 poll-interval recorder (`HOTLAP_STITCH_LOG`)**:
  - Added `TaskStitchRecorder` (`from_env`, `to_path`, `instrument`, `spawn`, `path`, `register_label`, `flush`) and `InstrumentedFuture` to record poll intervals for `block_on` root futures, spawned tasks, and nested futures on stable Rust.
  - Built on lock-free 1,024-slot per-thread `[AtomicU64; 2]` rings (zero per-poll mutexes) with per-ring liveness tracking, raw monotonic ticks (`mach_absolute_time` on macOS, `CLOCK_MONOTONIC` on Linux, `Instant` fallback elsewhere) with the host timebase and provenance flags in the 32-byte `HSTL` v2 header (`header[5]`), and thread-homogeneous 16-byte `TAG_POLL_CHUNK_16` batches (plus 45-byte `TAG_POLL_WIDE` fallback).
  - Tracked background write failures (including ring overflow after failed drains) via `AtomicBool` and surfaced them from `TaskStitchRecorder::flush`.
- **Zero-disk summary mode (`HOTLAP_STITCH_MODE=summary` / `with_summary_only`)**:
  - Added `TaskStitchRecorder::with_summary_only(bool)` and `HOTLAP_STITCH_MODE=summary` (`STITCH_MODE_ENV`, matched case-insensitively) to fold worker rings into bounded in-process duration sketches (512-sample exact spill threshold into fixed log-linear histograms) without streaming poll records to disk, writing a compact `TAG_SUMMARY_SNAPSHOT` record on `flush()`.
- **Stable runtime metrics sampler (`HOTLAP_RUNTIME_METRICS_LOG`)**:
  - Added `RuntimeMetricsRecorder` (`from_env`, `to_path`, `path`, `capture_snapshot`, `record_snapshot`, `spawn_sampler`, `flush`), `RuntimeMetricsGuard` (`finish` and `Drop`), `RuntimeMetricsSnapshot`, and `WorkerMetricsSnapshot`.
  - Samples stable `tokio::runtime::RuntimeMetrics` counters on a dedicated `hotlap-rt-metrics` OS thread (1 ms minimum interval clamp, first-error retention propagated from `finish()`) into schema v1 JSONL lines (`num_workers`, `num_alive_tasks`, `global_queue_depth`, and per-worker `total_busy_ns`, `park_count`, `park_unpark_count`).
- **Optional `tracing` subscriber layer (`features = ["tracing"]`)**:
  - Added `HotlapTracingLayer`, `layer(&recorder)`, and `layer_from_env()` emitting non-overlapping active OS-thread span segments (per-layer thread-local stacks, idempotent cached labels, splitting parent segments at nested child enter/exit boundaries) with static metadata labels only (`[span] <target>::<name>`); span field values and dynamic strings are never recorded.
- **Optional runtime-wide hooks (`features = ["runtime-hooks"]` + `--cfg tokio_unstable`)**:
  - Added `TaskStitchRecorder::install(&mut builder)` registering `on_task_spawn`, `on_task_terminate`, `on_before_task_poll`, and `on_after_task_poll`.
  - Added opt-in `TaskStitchRecorder::with_lifecycle_events(bool)` (disabled by default) and `TaskStitchRecorder::register_label(task_id, label)` to override default `file:line:col` spawn labels for live tasks.
- **Packaging**:
  - Added self-contained `README.md`, dual `Apache-2.0 OR MIT` license files (`LICENSE-APACHE`, `LICENSE-MIT`), and `[package.metadata.docs.rs]` configuration (`all-features = true`, `--cfg tokio_unstable`).

### Notes

- If you store a `TaskStitchRecorder` in a `static OnceLock<TaskStitchRecorder>`, call `flush()` explicitly during shutdown because `Drop` does not run on process exit.
- Tokio's `current_thread` `block_on` root future uses `ParkThread` directly and bypasses `run_task` hooks, so `runtime-hooks` does not see `block_on` roots and inter-poll idle time does not inflate hook records. Wrap the root future with `TaskStitchRecorder::instrument` to record its polls directly.
