# hotlap-tokio

Opt-in Tokio instrumentation crate for [Hot Lap](https://github.com/mjc/hotlap). It records `(os_tid, start_unix_ns, end_unix_ns, task_id, label)` poll intervals (and optional task lifecycle events) in a compact append-only little-endian binary stream (`HSTL` v2) written to `HOTLAP_STITCH_LOG`, plus stable Tokio runtime metrics JSONL snapshots written to `HOTLAP_RUNTIME_METRICS_LOG`. Hot Lap reads the stream to stitch instrumented work into OS worker-thread flamegraph stacks (`xctrace` on macOS) and summarize per-poll latency tails without `console-subscriber` gRPC overhead.

## Requirements

Default features (`runtime-metrics`) work on **stable Rust 1.101 or newer** (`edition = "2024"`) with **zero `RUSTFLAGS`** and no `--cfg tokio_unstable`.

Add `hotlap-tokio` from this repository (or as `hotlap-tokio = "0.3"` once published on crates.io):

```toml
[dependencies]
hotlap-tokio = { git = "https://github.com/mjc/hotlap" }
```

## Usage (stable Rust, default features)

Wrap futures with `TaskStitchRecorder::instrument` (returning `InstrumentedFuture`) or spawn them with `TaskStitchRecorder::spawn` to record poll intervals (including `block_on` root futures and nested futures). Pair it with `RuntimeMetricsRecorder` to sample stable `tokio::runtime::RuntimeMetrics` counters on a background OS thread:

```rust
use std::time::Duration;

use hotlap_tokio::{RuntimeMetricsRecorder, TaskStitchRecorder};

fn main() -> std::io::Result<()> {
    let recorder = TaskStitchRecorder::from_env()?;
    let metrics = RuntimeMetricsRecorder::from_env()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let guard = metrics
        .as_ref()
        .map(|m| m.spawn_sampler(rt.handle().clone(), Duration::from_millis(250)));

    rt.block_on(async {
        let task = if let Some(rec) = &recorder {
            rec.spawn("worker", async {
                tokio::task::yield_now().await;
            })
        } else {
            tokio::spawn(async {
                tokio::task::yield_now().await;
            })
        };
        let _ = task.await;
    });

    if let Some(guard) = guard {
        guard.finish()?;
    }
    drop(rt);
    if let Some(rec) = &recorder {
        rec.flush()?;
    }
    Ok(())
}
```

Run directly with environment variables or through `hotlap async --async-backend hstl`:

```sh
HOTLAP_STITCH_LOG=/tmp/stitch.hstl \
HOTLAP_RUNTIME_METRICS_LOG=/tmp/runtime-metrics.jsonl \
cargo run
```

`TaskStitchRecorder::from_env()` and `RuntimeMetricsRecorder::from_env()` return `Ok(None)` when `HOTLAP_STITCH_LOG` (`STITCH_LOG_ENV`) or `HOTLAP_RUNTIME_METRICS_LOG` (`RUNTIME_METRICS_LOG_ENV`) is unset or empty. Use `TaskStitchRecorder::to_path(path)` or `RuntimeMetricsRecorder::to_path(path)` to configure output paths directly (`path()` returns the configured `&Path`).

`metrics.spawn_sampler(handle, interval)` (or `metrics.spawn_named_sampler(handle, "worker-0", interval)`) returns a `RuntimeMetricsGuard` that registers the runtime with the recorder's single shared OS thread (`hotlap-rt-metrics`) and writes schema v1 JSONL lines (`RuntimeMetricsSnapshot` with optional `runtime_id` and `runtime_name`, `num_workers`, `num_alive_tasks`, `global_queue_depth`, and per-worker `WorkerMetricsSnapshot` fields `total_busy_ns`, `park_count`, `park_unpark_count`, or `null` on targets without 64-bit atomics). One recorder can monitor multiple `current_thread` and multi-thread runtimes in the same process without worker index collisions. Use `RuntimeMetricsRecorder::capture_snapshot(&handle)`, `capture_named_snapshot(&handle, name)`, `metrics.record_snapshot(&handle)`, or `metrics.record_named_snapshot(&handle, name)` for manual snapshots, and `metrics.flush()` to flush buffered lines. Call `guard.finish()` (or let the guard drop) to unregister the runtime, wait for any in-flight sample (joining the shared thread when the last guard finishes), record a final snapshot, and flush the file.

With `default-features = false`, the core `HSTL` v2 recorder and `TaskStitchRecorder::instrument` compile with no Tokio dependency (`TaskStitchRecorder::spawn` requires `runtime-metrics` or `runtime-hooks`).

If you store a `TaskStitchRecorder` in a `static OnceLock<TaskStitchRecorder>`, call `flush()` explicitly during shutdown because `Drop` does not run on process exit.

## Optional features

### `tracing`

Enable `features = ["tracing"]` (keeping `runtime-metrics` enabled by default unless `default-features = false`) to emit active `tracing` span segments into the same `HSTL` v2 stream using `HotlapTracingLayer`:

```rust
use tracing_subscriber::layer::SubscriberExt as _;

let tracing_layer = hotlap_tokio::layer_from_env()?;
let subscriber = tracing_subscriber::registry().with(tracing_layer.clone());
let _guard = tracing::subscriber::set_default(subscriber);
// ...
if let Some(layer) = tracing_layer {
    layer.flush()?;
}
```

- `hotlap_tokio::layer_from_env()` reads `HOTLAP_STITCH_LOG` (and optional `HOTLAP_STITCH_MODE`), owns the underlying `TaskStitchRecorder`, and flushes it when the last clone drops. Call `HotlapTracingLayer::flush(&self)` explicitly during shutdown if installed in a global subscriber.
- `hotlap_tokio::layer(&recorder)` borrows a lightweight handle to an existing `TaskStitchRecorder` and does not flush on drop; call `recorder.flush()` during shutdown.

Labels use static metadata only (`[span] <target>::<name>`); span field values and dynamic user strings are never recorded. Nested intervals split at child enter/exit boundaries so each tick is attributed to the innermost active span on the OS thread. Because `tracing` spans can be entered in synchronous code or inside future `Drop` implementations, these segments reflect active span enters rather than exact Tokio task polls.

### `runtime-hooks` and `runtime-hooks-if-unstable`

Enable `features = ["runtime-hooks"]` and compile with `RUSTFLAGS="--cfg tokio_unstable"` to register runtime-wide `on_task_spawn`, `on_task_terminate`, `on_before_task_poll`, and `on_after_task_poll` hooks automatically:

```rust
let mut builder = tokio::runtime::Builder::new_multi_thread();
builder.enable_all();
if let Some(rec) = &recorder {
    rec.install(&mut builder);
}
let rt = builder.build()?;
```

This works on stable Rust (no nightly toolchain is needed). For Cargo projects, `cargo hotlap async --async-backend hstl --runtime-hooks` adds `--cfg tokio_unstable` in an isolated target directory (`<target_dir>/hotlap-runtime-hooks` unless `CARGO_TARGET_DIR` is set). Enabling `runtime-hooks` without `--cfg tokio_unstable` triggers a compile-time error so misconfigured builds never silently record zero polls.

If your downstream crate runs CI with `--all-features` without `RUSTFLAGS="--cfg tokio_unstable"`, depend on `runtime-hooks-if-unstable` instead of `runtime-hooks` (for example `hotlap-tokio = ["dep:hotlap-tokio", "hotlap-tokio/runtime-hooks-if-unstable"]`) and gate `rec.install(&mut builder)` behind `#[cfg(all(feature = "hotlap-tokio", tokio_unstable))]`. Builds without `tokio_unstable` compile cleanly with stable APIs only; builds with `RUSTFLAGS="--cfg tokio_unstable"` enable `TaskStitchRecorder::install` automatically.

With hooks installed, call `rec.register_label(task_id, "worker")` with a live task's numeric ID to replace its default `file:line:col` spawn location label for subsequent polls.

## Configuration and notes

- **Summary-only mode (`HOTLAP_STITCH_MODE=summary` / `with_summary_only`)**: For high-RPS latency-only captures that do not need per-poll OS flamegraph stitching, set `HOTLAP_STITCH_MODE=summary` (`STITCH_MODE_ENV`, matched case-insensitively) or call `TaskStitchRecorder::with_summary_only(true)`. Worker rings fold into bounded in-process sketches without writing poll records to disk and emit one compact `TAG_SUMMARY_SNAPSHOT` record on `flush()`.
- **Lifecycle events (`with_lifecycle_events`)**: Under `runtime-hooks`, spawn and terminate records are disabled by default so poll-only `HOTLAP_STITCH_LOG` captures stay minimal. Call `TaskStitchRecorder::with_lifecycle_events(true)` to emit them alongside poll intervals.
- **`current_thread` `block_on` root future**: Tokio's `current_thread` `block_on` root future bypasses `run_task` and its hooks (it uses the `ParkThread` waker directly), so `runtime-hooks` does not see `block_on` roots and inter-poll idle time does not inflate hook records. Wrapping the root future with `TaskStitchRecorder::instrument` records its polls directly.

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.
