# hotlap-rayon

Label Rayon work on stable Rust and profile it with Hot Lap. Reports show
execution time by label and OS thread, duration percentiles, and worker
utilization for each registered pool. The recorder shares Hot Lap's HSTL writer
and metrics sampler with `hotlap-tokio`. A Rayon-only program needs no Tokio
runtime or unstable compiler flags.

## Profile a parallel iterator

Add the crate from a local Hot Lap checkout. Adjust the path to match yours.

```toml
[dependencies]
rayon = "1.12"
hotlap-rayon = { path = "../hotlap/crates/hotlap-rayon" }
```

Call `current_pool` once from your main thread to register the global pool.
Registration uses a broadcast to identify workers. Do this before starting
work that could block them.

```rust
use hotlap_rayon::RayonRecorder;
use rayon::prelude::*;

fn main() -> std::io::Result<()> {
    let recorder = RayonRecorder::from_env()?;
    let jobs = recorder.current_pool("compute");
    let sum = (0_u64..1024)
        .into_par_iter()
        .map(jobs.map("square", |x| x * x))
        .sum::<u64>();
    println!("{sum}");
    jobs.finish()
}
```

Run your program under the Hot Lap CLI from the same checkout.

```sh
hotlap async --async-backend hstl --out hotlap-runs/rayon -- ./my-app
hotlap plumbing summarize hotlap-runs/rayon
```

Hot Lap sets `HOTLAP_STITCH_LOG` and `HOTLAP_RUNTIME_METRICS_LOG`. Without
either output, the wrappers run your code without recording it. To reduce
disk usage, set `HOTLAP_STITCH_MODE=summary`. Summary mode keeps duration
distributions and worker totals but discards the individual intervals needed
for OS stack stitching.

## Profile an existing pool

Register a named pool once and reuse the registration. The
[example](examples/profile.rs) combines a parallel iterator with a join.

```rust
let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build()?;
let jobs = recorder.pool(&pool, "images");
let (a, b) = pool.join(
    jobs.instrument("decode", || decode(input)),
    jobs.instrument("metadata", || metadata(input)),
);
let result = jobs.install("render", || render(a, b));
jobs.finish()?;
```

- Use `instrument` for a closure passed to `join` or a scope. Timing starts
  when the closure runs. Callbacks invoked outside the registered pool run
  without attribution.
- `install`, `spawn`, and `spawn_fifo` submit work to an explicit pool.
  Wait for detached jobs before calling `finish`. It returns `WouldBlock`
  if a job still owns a registration. Remaining jobs retain the writers.
- `map` groups callback intervals by label under task ID zero. For very
  small items, profile a chunk at a time to reduce measurement overhead.
- For lifecycle records, pass a `TaskStitchRecorder` configured with
  `with_lifecycle_events(true)` to `RayonRecorder::default().with_stitch(...)`
  in an `Arc`. Iterator items have no separate submission or termination.
- If your app uses Tokio too, open each output once. Use `with_stitch` and
  `with_metrics` to share the same `Arc` writers across runtimes. Opening an
  output twice truncates it. The optional `tracing` feature exposes the
  tracing layer for the same writer.

## Read the measurements

Coverage is `selected_jobs`. Only wrapped work contributes. A nested callback
splits its parent's interval so each segment belongs to one label on that
thread. Percentiles describe segment durations. Time spent waiting inside a
job counts toward its elapsed time. It does not measure CPU consumption.

The default `runtime-metrics` feature records one initial and one final
snapshot plus a sample every 100 ms. Use `with_interval` to change the period
or `snapshot` to inspect a pool directly. Peaks between samples can be missed.

| Field | Rayon measurement |
| --- | --- |
| `num_alive_tasks` | Submitted jobs still pending or running, plus active wrapped callbacks |
| `global_queue_depth` | External submissions through the pool wrapper waiting to start |
| `total_busy_ns` | Time inside instrumented work on each worker, counting nested work once |
| `park_count`, `park_unpark_count` | Unavailable on stable Rayon |

Stable Rayon exposes no pool-wide job hooks, steal counters or per-worker
queue histories. Hot Lap cannot infer those from the wrapped callbacks.
