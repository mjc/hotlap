# Rayon scheduler instrumentation prototype

This prototype instruments the cached `rayon-core` 1.13.0 source tree without
changing Hot Lap's manifests or dependency graph. `prepare.sh` copies the exact
cached registry source to `target/rayon-scheduler/rayon-core-1.13.0` and applies
the checked-in patch there. It never edits Cargo's registry cache.

Fetch the dependency once and run the smoke workload from the checkout root.

```sh
cargo fetch --manifest-path crates/hotlap-rayon/Cargo.toml
scripts/rayon-scheduler/smoke.sh
```

The script builds only a temporary example under `target/rayon-scheduler`, with
`CARGO_BUILD_JOBS=2`, then validates the JSONL trace. The output is
`target/rayon-scheduler/events.jsonl`.

## Try it in an existing app

Run `scripts/rayon-scheduler/prepare.sh` in Hot Lap and save the absolute
path it prints. From your application directory, use Cargo's `paths`
override to build with the patched crate.

```sh
RAYON_CORE_PATH="/path/to/hotlap/target/rayon-scheduler/rayon-core-1.13.0"
cargo --config "paths=[\"$RAYON_CORE_PATH\"]" build --release
hotlap async --async-backend hstl --out hotlap-runs/scheduler -- ./target/release/my-app
```

The CLI sets `HOTLAP_RAYON_SCHEDULER_LOG`. It saves the event stream in
`profile.raw.rayon-scheduler.jsonl` and reports counts in
`summary.json` under `rayon.scheduler_events`. Inspect `rayon.scheduler` for queue
delays, park durations, stolen jobs, incomplete pairs and dropped events.
When the trace contains complete, timed dependency edges, run
`hotlap analyze hotlap-runs/scheduler --lane rayon_critical` to explore
the longest observed acyclic dependency chain. Child time is limited to the
interval when its parent waited; concurrent multi-child waits (`scope` /
`scope_fifo`) attribute only the dominant child so siblings are not double
counted. Cross-pool hops emit a `pool-<id>` frame. Uninstrumented external
synchronization is excluded. Panicked or cancelled waits and jobs are flagged
in `critical_path_status` and `critical_path_bounds`.

Check the selected dependency with `cargo tree -i rayon-core` and inspect the
JSONL file. Cargo path overrides require the replacement crate's version to
match exactly; this patch is for 1.13.0. Rebuild the app after preparing the
patched source. Setting the environment variable only at run time enables
logging; leaving it unset disables output and avoids job ID allocation and TLS
tracking in the patched scheduler.

## Architecture

The patch splits observation into two modules with no added dependencies:

- `src/observer.rs` (`pub mod observer`): sink-agnostic `SchedulerObserver`
  trait, `Event`, `EventKind`, `set_observer`, `is_enabled`, and `flush`. It
  has no Hot Lap dependency, no environment variable reads, and no file I/O.
  When disabled, hooks return after a single `OnceLock::get()` check.
  Observer calls are guarded against re-entrancy and wrapped in `catch_unwind`.
- `src/hotlap_sink.rs` (private): opt-in bounded, buffered JSONL writer enabled
  by `HOTLAP_RAYON_SCHEDULER_LOG`. Each thread buffers events locally (512 per
  worker, 128 per external thread) and moves full batches into a bounded queue
  (128 batches max, ~65,536 queued events) drained by a dedicated background
  writer thread using fast integer serialization into a 256 KiB `BufWriter<File>`.
  Workers never format JSON or call `flush()` on hot paths or on `park`. When
  the queue is full or the writer fails to open/exits, excess batches are
  dropped into atomic `dropped` counters and reported in a `loss` record on the
  next write; open/write/flush failures increment `io_errors`. Lock ordering is
  strictly acyclic (`slots` standalone, `slot.buf -> queue`, condvar wait only
  after releasing `slots` and `slot.buf`). Partial batches drain asynchronously
  on worker sleep, worker exit, and TLS drop, and synchronously via a flush
  barrier on external `in_worker_cold` return, `Registry::terminate`, and
  `observer::flush()`.

## Event schema

Each line holds one JSON object.

```json
{"kind":"enqueue","worker":null,"pool_id":1,"tid":123456,"job_id":1,"pid":9999,"mono_ns":104200,"unix_ns":1790000000000000000}
```

- `kind`: one of `enqueue`, `dequeue`, `steal`, `start`, `end`, `park`,
  `wake`, `join_wait`, `join_resume`, `scope_spawn`, `scope_wait`,
  `scope_resume`, or `loss`.
- `worker`: zero-based Rayon worker index in `pool_id`, or `null` for
  non-worker threads, cross-pool injections, and sink-wide `loss` records.
- `pool_id`: optional positive monotonic numeric process-local pool ID (omitted
  on sink-wide `loss` records).
- `tid`: optional OS thread ID (`pthread_threadid_np` on macOS, `gettid` on
  Linux). A wake records the caller’s TID and the target worker’s index.
- `job_id`, `parent_id`: optional positive process-local job IDs. `parent_id`
  is a creation edge emitted on `enqueue` and `start`.
- `child_id`: present alongside the waiting/spawning `job_id` on `join_wait`,
  `join_resume`, and `scope_spawn`.
- `child_pool_id`: optional target pool ID emitted on cross-pool `join_wait` /
  `join_resume` (`in_worker_cross`), `scope_spawn`, and cross-pool
  `scope_wait` / `scope_resume`. Defaults to `pool_id` when omitted.
- `scope_id`: positive process-local scope ID emitted on `scope_spawn`,
  `scope_wait`, and `scope_resume` for `scope` and `scope_fifo` created inside
  a Rayon job.
- `status`: optional unwind status (currently `"panicked"`) emitted on `end`,
  `join_resume`, and `scope_resume` when a job or waited scope unwinds; omitted
  on normal completion.
- `dropped`, `io_errors`: emitted on `loss` records reporting events dropped
  due to writer contention or failed I/O and failed open/write/flush operations.
- `pid`: OS process ID.
- `mono_ns`: monotonic nanoseconds since the first observation in the process.
- `unix_ns`: wall-clock nanoseconds since the Unix epoch.

Job and scope IDs are unique within one process, not stable across runs. Queue
events describe `rayon-core`'s instrumented `JobRef` boundaries; FIFO wrapper
jobs can appear as their own events, and inner `scope_fifo` / `spawn_fifo` jobs
emit their own `enqueue` when queued into the FIFO. `oper_a` in `join()` runs
inline under the calling job's `job_id`, so `join_wait`/`join_resume` edges
link that waiting job to stolen `job_b`'s `child_id`. Cross-pool
`in_worker_cross` (for example `ThreadPool::install` called from another pool)
emits `join_wait`/`join_resume` with `child_pool_id`. `end`, `join_resume`,
and `scope_resume` are emitted by drop guards, including on panic recovery.

Run `scripts/rayon-scheduler/bench.sh` to compare unpatched baseline, disabled,
and enabled overhead under `target/rayon-scheduler` without building root or
workspace crates.
