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
`summary.json` under `rayon.scheduler_events`.

Check the selected dependency with `cargo tree -i rayon-core` and inspect the
JSONL file. Cargo path overrides require the replacement crate's version to
match exactly; this patch is for 1.13.0. Rebuild the app after preparing the
patched source. Setting the environment variable only at run time enables
logging; leaving it unset disables output and avoids job ID allocation and TLS
tracking in the patched scheduler.

## Event schema

Each line holds one JSON object.

```json
{"kind":"enqueue","worker":null,"job_id":1,"unix_ns":1790000000000000000}
```

`kind` is one of `enqueue`, `start`, `end`, `dequeue`, `steal`, `park`, or
`wake`. `worker` is a zero-based Rayon worker index or `null` on a non-worker
thread. `job_id` and `parent_id` are optional positive process-local integers.
`parent_id` is omitted if no instrumented parent exists. Otherwise the parent is
the current job when the child `JobRef` was created. `unix_ns`
is wall-clock nanoseconds since the Unix epoch. Job IDs are unique within one
process, but are not stable across runs. Queue events describe Rayon-core's
instrumented `JobRef` boundaries. FIFO wrapper jobs can therefore appear as
their own events. The prototype does not emit labels or closure names.

The trace is written through a shared mutex and flushed for each record, so
logging can materially change scheduling and throughput. This is an
prototype for investigating scheduler behavior. File creation or write failures
are ignored to preserve scheduler behavior. Events cover injection and local
enqueue, local dequeue, successful steals, job start/end, and worker park/wake.
Parent IDs describe job creation. They omit other latch dependencies. `end` is emitted by a
drop guard, including when a job unwinds.
