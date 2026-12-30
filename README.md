# Hot Lap

Hot Lap helps you find out why a program is slow.

Run your usual command through Hot Lap to see where it spends CPU time, how much
memory it allocates, which system calls take the longest, or when its threads
are waiting. Inspect the results in your terminal, open an interactive
flamegraph, or read the same evidence from a script or coding agent.

After you change the program, record another profile and compare the two.

Hot Lap 0.2.0 supports native profiling on Linux and macOS. It uses the
profiling tools available on each platform and saves the recording, summaries,
and analysis artifacts together. You can return to a capture after the
program has exited.

It includes two commands:

- `hotlap` profiles an executable or attaches to a running process for CPU
  sampling. It also analyzes saved recordings and flamegraphs.
- `cargo hotlap` builds and profiles a Rust binary, example, test, or benchmark.

Your application does not need to use Rust or link a profiling library.

## Install

Install both executables (`hotlap` and `cargo-hotlap`, requires Rust 1.91 or
newer / 2024 edition) from Git, or from crates.io once `0.2.0` is published.
For local source or Nix builds, see
[Installing from source and Nix](#installing-from-source-and-nix).

```sh
cargo install --git https://github.com/mjc/hotlap --bin hotlap --bin cargo-hotlap hotlap
```

Once `0.2.0` is published on crates.io:

```sh
cargo install hotlap --locked
```

Check the installation.

```sh
hotlap --version
cargo hotlap --version
```

For CPU profiling, Linux needs `perf` and permission to record performance
events. macOS needs Xcode with `xctrace` and permission to record the target.

Other measurements use different tools. See
[Platform requirements](#platform-requirements) for the complete list or
[Installing from source and Nix](#installing-from-source-and-nix) for other
installation methods.

## Find your first hotspot

Suppose indexing a directory takes longer than you expect. Replace
`./indexer data/` with the command you normally run.

```sh
hotlap cpu --out hotlap-runs/before -- ./indexer data/
hotlap analyze hotlap-runs/before top --self
```

The first command runs the program and records a CPU profile. The second
ranks the functions at the deepest visible point in the sampled stacks.

To see which functions account for the most work, including the functions
they call, leave off `--self`.

```sh
hotlap analyze hotlap-runs/before top
```

Open `hotlap-runs/before/flamegraph.svg` in a browser to explore the call
paths. Each frame's width represents its share of the recorded sample
weight. A wide frame near the bottom of a stack can lead you to the
application operation responsible for expensive work further up.

You can also inspect the recording summary and search for a function by
name.

```sh
hotlap plumbing summarize hotlap-runs/before
hotlap analyze hotlap-runs/before search parse
```

For useful function names and call stacks, profile an optimized build with
debug information and unwind metadata or frame pointers. Very short runs
can finish before the sampler observes enough work.

**Keep recordings you want to compare in separate directories.** The
default output directory is `hotlap-runs/latest`. Reusing `--out` (or the
default) removes previous Hot Lap generated artifacts when the directory is
prepared for a new capture, so a rerun does not keep the old recording. A
failed recording can leave an incomplete result.

## Choose a measurement

Start with the question you want to answer.

| Question | Command | What to inspect |
| --- | --- | --- |
| Where does the program spend CPU time? | `hotlap cpu` | Hot functions, call paths, thread activity |
| How much memory does it allocate and retain? | `hotlap memory` | Allocation counts, peak live heap, temporary allocations, reported leaks |
| Which system calls take the longest? | `hotlap latency` | Call counts and cumulative time by system call |
| Why are threads spending time off the CPU? | `hotlap offcpu` | Scheduler waits, scheduling delays, or blocked stacks, depending on the recorder |
| Are my async runtime's tasks or worker threads waiting? | `hotlap async` | Tokio polls, Rayon job intervals and worker metrics with `--async-backend hstl`, optional `tokio-console` task lanes, or OS worker-thread scheduling and waits |

Each profiling command records one kind of measurement. Running another
profiling command launches the workload again unless you explicitly attach
to a running process. Take that into account for commands that modify data
or have other side effects.

### Investigate memory use

If a CPU profile shows substantial allocator activity, or the program's
memory use grows unexpectedly, record a heap profile.

```sh
hotlap memory --out hotlap-runs/heap -- ./indexer data/
hotlap plumbing summarize hotlap-runs/heap
```

Compare the total allocation count with the peak live heap. A program can
allocate and free many short-lived objects while keeping relatively little
memory live at any one time.

Heap measurements describe allocations observed by the recorder. Resident
memory also includes other resources such as mapped files and thread stacks.

Linux uses `heaptrack` and `heaptrack_print`, either launching a command or
attaching to a running process with `hotlap memory --pid <PID> --duration-secs <N>`.
Some byte totals come from rounded values in the native report, and PID attach
records only allocations made during the attach window. On macOS, Hot Lap
collects a memory graph at normal process exit and analyzes allocation history
and reported leaks. The two platforms can report different allocation sizes and
totals.

### Investigate system calls

A program can spend much of its elapsed time inside system calls even when
its CPU profile looks unremarkable.

```sh
hotlap latency --out hotlap-runs/syscalls -- ./indexer data/
hotlap plumbing summarize hotlap-runs/syscalls
```

The summary ranks system calls by cumulative measured duration. Look at both
the number of calls and the time they account for. Many small reads suggest
a different investigation from a few long waits.

System call durations from concurrent threads can overlap. Adding them
together does not give you the program's elapsed time.

### Investigate waiting threads

When a workload is slow and CPU utilization is low, record an off-CPU
profile.

```sh
hotlap offcpu --out hotlap-runs/waits -- ./indexer data/
hotlap plumbing summarize hotlap-runs/waits
```

The available evidence depends on the host.

- On Linux, Hot Lap probes `perf sched` first and then `bpftrace` if
  necessary. `perf sched` reports per-thread wait, scheduling delay, and
  running time in milliseconds. `bpftrace` attributes off-CPU nanoseconds
  to kernel stacks captured at switch-out.
- On macOS, Xcode's System Trace reports thread states in nanoseconds.
  Hot Lap also produces a flamegraph when the trace contains usable
  blocked user-space stacks.

You can select a Linux recorder explicitly.

```sh
hotlap offcpu --offcpu-method perf-sched --out hotlap-runs/scheduler -- ./indexer data/
hotlap offcpu --offcpu-method bpftrace --duration-secs 30 --out hotlap-runs/blocked -- ./indexer data/
```

**Check whether the workload finished.** `--duration-secs` defaults to
3,600 seconds. It bounds Linux `bpftrace` recordings (off-CPU, async
OS-thread fallback, and dual captures), CPU attachment, Linux memory
attachment, and `tokio-console` or dual `hstl --with-os-threads` async
captures. Standalone `--async-backend hstl`
rejects `--duration-secs` before launching (pass `--with-os-threads` when you
need a duration bound). A `bpftrace` recording can stop the launched workload
when its
duration limit expires, and the command can still exit `0` with
`"workload_outcome": "duration_limited"` in `summary.json`. `perf sched` and a
launched CPU workload are not stopped by this limit: `perf sched` runs until
the workload exits, and a launched CPU command finishes on its own. Exclude
duration-limited workloads from performance comparisons.

For async applications, `hotlap async` defaults to `--async-backend auto`.
When no task-level source is configured, it falls back to the OS worker-thread
recorders above, records `scope: "os_threads"` in `summary.json`, and records
`fallback_reason` plus a scope line in `run.json` `diagnostics`. That fallback
does not attribute waits to individual futures, tasks, or executor queues.

```sh
hotlap async --out hotlap-runs/workers -- ./indexer data/
hotlap plumbing summarize hotlap-runs/workers
```

Pass `--async-backend os-threads` to force OS worker-thread profiling.

#### Profile Tokio tasks on stable Rust (`hstl` / `hotlap-tokio`)

The default `hotlap` build includes the native `hstl` backend. It requires
neither `console-subscriber` nor `--cfg tokio_unstable`. Because `auto` does
not select `hstl` automatically, pass `--async-backend hstl` explicitly.

Add the `crates/hotlap-tokio` crate from this repository (or
`hotlap-tokio = "0.2"` once published on crates.io) to your application's
dependencies (default features enable `runtime-metrics`, with zero `RUSTFLAGS`),
wrap futures with `instrument` or `spawn`, and flush on shutdown:

```rust
let recorder = hotlap_tokio::TaskStitchRecorder::from_env()?;
let metrics = hotlap_tokio::RuntimeMetricsRecorder::from_env()?;
let guard = metrics
    .as_ref()
    .map(|m| m.spawn_sampler(rt.handle().clone(), std::time::Duration::from_millis(250)));

rt.block_on(async {
    let task = match &recorder {
        Some(rec) => rec.spawn("read_orders", work()),
        None => tokio::spawn(work()),
    };
    let _ = task.await;
});

if let Some(guard) = guard {
    guard.finish()?;
}
if let Some(rec) = &recorder {
    rec.flush()?;
}
```

Launch the workload through Hot Lap. It sets `HOTLAP_STITCH_LOG` and
`HOTLAP_RUNTIME_METRICS_LOG` inside the run directory, records
`profile.raw.task-stitch.hstl` and `profile.raw.runtime-metrics.jsonl`, and
summarizes both:

```sh
hotlap async --async-backend hstl --out hotlap-runs/hstl -- ./my-app
hotlap plumbing summarize hotlap-runs/hstl
cargo hotlap async --async-backend hstl --out hotlap-runs/hstl-cargo
```

In `summary.json`, `instrumentation` records `runtime`, `instrumentation`,
`coverage`, `tokio_unstable`, and `capabilities` so scripts and agents can tell
`selected_futures` (`instrumented_futures`) apart from runtime-wide task
observation. See [crates/hotlap-tokio/README.md](https://github.com/mjc/hotlap/blob/main/crates/hotlap-tokio/README.md)
for `OnceLock` shutdown flushing and `HOTLAP_STITCH_MODE=summary`.

To capture OS worker threads alongside the `hstl` stream (and, on macOS,
stitch task labels into `stacks.stitched.folded` and the `stitched_os_threads`
lane), pass `--with-os-threads`:

```sh
hotlap async --async-backend hstl --with-os-threads --out hotlap-runs/hstl-dual -- ./my-app
```

Linux dual capture requires permission to run `bpftrace` because `perf sched`
does not provide folded stacks. On macOS, Hot Lap records System Trace with
`xctrace`.

#### Profile Rayon jobs on stable Rust

Start with a normal CPU capture. When Hot Lap recognizes Rayon symbols, the
report breaks down sampled work into scheduler, iterator and application code.
It also shows worker balance when the capture identifies workers. For Linux perf,
worker balance uses sample counts. The report lists event weights separately
because perf adjusts the sampling period. When the recording preserves thread
IDs, workers with the same name get separate rows. Copy a worker ID from
`summary.json` to inspect its stacks.

```sh
hotlap cpu --out hotlap-runs/cpu -- ./my-app
hotlap analyze hotlap-runs/cpu --lane rayon_scheduler
hotlap analyze hotlap-runs/cpu --lane rayon_application
hotlap analyze hotlap-runs/cpu --lane rayon_iterator
hotlap analyze hotlap-runs/cpu --lane rayon_worker:pid:123/tid:456
```

To see how the program responds to different thread counts, run a repeatable
workload. This example launches the command 20 times.

```sh
hotlap scale --threads 1,2,4,8 --trials 5 -- ./my-app
```

Hot Lap rotates the order each round and compares median wall time against
the one-thread request. It sets `RAYON_NUM_THREADS`. Applications that build
their own pools can override that value, so the table shows requested sizes.
Use `--json` for machine-readable results.

Add `--diagnostics DIR` to check the pool size and inspect scheduling pressure.
Choose a new directory. After the timing trials, Hot Lap launches the command
once more per size and saves a runtime profile under `DIR/<size>/runtime`.
It reports child CPU time and context switches for that run. An instrumented
app can also report its Rayon pools, queue depths and mixed runtime activity.
If Hot Lap cannot verify a single matching pool for a comparison or its
one-worker baseline, it withholds the diagnostic speedup and efficiency.

```sh
hotlap scale --threads 1,2,4 --trials 3 --diagnostics runs/scale -- ./my-app
hotlap plumbing summarize runs/scale/2/runtime
```

With `--diagnostics`, each of `--heap` and `--hardware` adds another launch per
size. They save native allocation and sampled CPU profiles under `heap` and
`hardware`. The latter requests cycles on Linux and reports the xctrace
weight unit on macOS. Only the original timing trials enter the wall-time
statistics. Use a workload you can safely repeat.

Use [`hotlap-rayon`](https://github.com/mjc/hotlap/tree/main/crates/hotlap-rayon)
to label parallel iterator callbacks, joins and jobs submitted to a thread pool.
For the global pool, register it before the first parallel operation.

```rust
use rayon::prelude::*;

let recorder = hotlap_rayon::RayonRecorder::from_env()?;
let jobs = recorder.current_pool("compute");
let values: Vec<_> = input.par_iter().map(jobs.map("decode", decode)).collect();
jobs.finish()?;
```

```sh
hotlap async --async-backend hstl --out hotlap-runs/rayon -- ./my-app
hotlap plumbing summarize hotlap-runs/rayon
```

The report shows duration percentiles by label, OS thread balance and sampled
pool utilization. Coverage is `selected_jobs`. Queue depth counts external
submissions through the wrapper. Use `build_pool` for worker CPU time, `join`
for branch migration and `profile` for partition sizes and reduction timing.
The [experimental scheduler patch](https://github.com/mjc/hotlap/tree/main/scripts/rayon-scheduler) can
record individual steals, parks and wakes in a separate build.

For queued jobs, `hotlap analyze hotlap-runs/rayon --lane rayon_queue`
shows total submission-to-start time by pool and label. Delays can overlap.
Full HSTL captures also report concurrency and the final stretch with just
one active worker. The timeline describes wrapped work, including any time
spent waiting inside it. For a mixed workload, share one
`TaskStitchRecorder` with `RayonRecorder::with_stitch` and the instrumented
Tokio futures. The report shows how long jobs and polls overlapped on
distinct threads and the peak number of workers during that overlap.
A runnable delay is a worker total. It cannot establish which runtime caused
the wait. Older mixed recordings lack the labels needed to separate jobs
from polls and retain their combined timeline.

#### Optional `hotlap-tokio` upgrades: `tracing` and `runtime-hooks`

- **`tracing` feature (`features = ["tracing"]`)**: Install
  `hotlap_tokio::layer_from_env()` or `hotlap_tokio::layer(&recorder)` in your
  `tracing_subscriber` registry to emit active span segments into the `HSTL` v2
  stream. Labels use static metadata only (`[span] <target>::<name>`); field
  values are never recorded. Because spans can be entered in synchronous code or
  during future `Drop`, `summary.json` marks these captures as `tracing_spans`
  with `coverage: "enabled_spans"` rather than exact task polls.
- **`runtime-hooks` feature (`features = ["runtime-hooks"]`)**: To capture
  every task spawned on a runtime without wrapping individual futures, enable
  `runtime-hooks` in `hotlap-tokio` and install hooks before building the
  runtime:

  ```rust
  let recorder = hotlap_tokio::TaskStitchRecorder::from_env()?;
  if let Some(recorder) = &recorder {
      recorder.install(&mut builder);
  }
  ```

  Call `recorder.register_label(task_id, "read_orders")` with a live task's
  numeric ID to replace its default `file:line:col` spawn location label for
  subsequent polls. Enabling `runtime-hooks` without `--cfg tokio_unstable`
  fails to compile; it still runs on stable Rust (no nightly toolchain
  required). For downstream crates whose CI runs `--all-features` without
  `RUSTFLAGS="--cfg tokio_unstable"`, enable `runtime-hooks-if-unstable`
  instead and gate `recorder.install(&mut builder)` on `#[cfg(tokio_unstable)]`.

  For Cargo targets, `cargo hotlap async --async-backend hstl --runtime-hooks`
  preserves your existing `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, or
  `.cargo/config.toml` flags, appends `--cfg tokio_unstable` only if absent,
  and builds in an isolated `<target_dir>/hotlap-runtime-hooks` directory
  (unless `CARGO_TARGET_DIR` is set). Pass `--async-backend hstl` so Hot Lap
  records the `hstl` stream (add `--with-os-threads` to capture OS worker
  threads alongside it). Hot Lap never injects `--cfg tokio_unstable`
  automatically:

  ```sh
  cargo hotlap async --async-backend hstl --runtime-hooks --out hotlap-runs/runtime-hooks
  ```

#### Optional `tokio-console` integration (`console-subscriber`)

To collect task-level scheduling delay, wake counts, and resource poll-op
counters over `console-subscriber`'s gRPC stream
(`InstrumentService::WatchUpdates`) on Linux and macOS, build or install Hot
Lap with `--features tokio-console`:

```sh
cargo install --path . --locked --features tokio-console
```

In the target Tokio application, add `console-subscriber` and enable Tokio's
`tracing` feature, call `console_subscriber::init()` at startup, and compile
with `RUSTFLAGS="--cfg tokio_unstable"`.

Launch the workload directly (Hot Lap sets an ephemeral local
`TOKIO_CONSOLE_BIND` when unset):

```sh
hotlap async --async-backend tokio-console --out hotlap-runs/tokio -- ./my-app
hotlap plumbing summarize hotlap-runs/tokio
```

Attach to a running instrumented process over TCP or a Unix domain socket
(`file://localhost/...`) without launching a command:

```sh
hotlap async --tokio-console-addr http://127.0.0.1:6669 --duration-secs 30 --out hotlap-runs/tokio-live
```

With `cargo hotlap async`, Hot Lap inspects `cargo metadata` and
`RUSTFLAGS`/`CARGO_ENCODED_RUSTFLAGS`/`.cargo/config.toml` and selects
`tokio-console` automatically when `console-subscriber` and `tokio_unstable`
are both enabled. Passing `--tokio-console-addr <URI>` without target or
trailing command flags attaches directly without building or launching:

```sh
RUSTFLAGS="--cfg tokio_unstable" cargo hotlap async --out hotlap-runs/tokio-cargo
cargo hotlap async --tokio-console-addr http://127.0.0.1:6669 --out hotlap-runs/tokio-live-cargo
```

Task-level captures record `scope: "tasks"` in `summary.json` with per-task
polls, busy, scheduled, and idle nanoseconds, wake and self-wake counts,
resource poll-op counts, lint warnings, raw update metadata in
`profile.raw.tokio-console.jsonl`, scoped folded stacks in
`stacks.tasks.busy.folded` and `stacks.tasks.scheduled.folded`, and an
interactive multi-lane `flamegraph.svg`. Each lane keeps its own scope, unit,
and 0–100% zoom scale; do not sum across lanes or with OS worker-thread waits.
`--async-endpoint <URI>` is the general alias for `--tokio-console-addr <URI>`.
To capture OS worker threads and `tokio-console` tasks simultaneously into one
multi-lane `flamegraph.svg`, pass `--with-os-threads` with a workload command:

```sh
hotlap async --async-backend tokio-console --with-os-threads --out hotlap-runs/dual -- ./my-app
```

For any `--with-os-threads` dual capture, check
`measurement.dual_completion.exit_code` in `run.json` or the `--json` output.
The `tasks` and `os_threads` entries under `dual_completion` report each
recorder's status, workload outcome, and cancellation signal. The workload can
exit successfully even if task collection fails. Both recorders can stop the
launched workload when `--duration-secs` expires.

Select one measurement when analyzing a multi-lane graph. Run
`hotlap analyze hotlap-runs/dual` to list available lanes, then choose one
for the report. A diff uses the same lane in both captures.

```sh
hotlap analyze hotlap-runs/dual --lane tasks_busy top
hotlap analyze hotlap-runs/dual --lane tasks_scheduled search worker
```

Attaching reports lifetime cumulative counters for retained tasks. Because
Tokio drives `block_on` with a `ParkThread` waker that emits no
`tokio::task::waker` events, `console-subscriber` folds inter-poll idle time
into `block_on`'s `scheduled_ns`; Hot Lap flags that row, ranks it by
`busy_ns`, and omits it from `stacks.tasks.scheduled.folded`.

## Compare a change

Keep the original CPU profile from the first example. After changing and
rebuilding the program, run it against the same input.

```sh
hotlap cpu --out hotlap-runs/after -- ./indexer data/
hotlap analyze hotlap-runs/before diff hotlap-runs/after --self
```

The report ranks functions by the absolute change in their share of
recorded sample weight. Positive values mean the function accounts for a
larger share in the second profile. Negative values mean its share fell.

For example, a function that goes from 30% to 20% has fallen by 10
percentage points. The program may have become faster, another operation
may have become more expensive, or both may have happened.

To check whether your change improved performance:

1. Use equivalent inputs, build settings, features, and warmup conditions.
2. Confirm that both runs completed the same work and produced the expected
   result.
3. Check the recorder, measurement units, and capture quality in both runs.
4. Measure elapsed time or throughput across repeated runs without the
   profiler. Repeat the unchanged version to see how much it varies.
5. Inspect the profiles for an explanation of the timing change. Check
   memory use or waiting time as well if the change could affect them.

Hot Lap 0.2.0 compares flamegraph coverage. You supply the timing measurements
and decide whether an improvement exceeds normal variation.

## Profile a Rust project

Run `cargo hotlap` from a Cargo project. It builds the target and passes
arguments after `--` to the resulting executable.

```sh
cargo hotlap cpu --bin indexer --out hotlap-runs/rust-cpu -- data/
hotlap analyze hotlap-runs/rust-cpu top --self
```

For an application with an unambiguous binary target, you can omit `--bin`.

```sh
cargo hotlap cpu -- --tui
```

By default, Hot Lap requests a release build for binaries, examples, and
tests. Benchmark targets use Cargo's benchmark build. Use `--dev` for a
development build or `--profile` to select a Cargo profile.

### Keep symbols in an optimized build

Define a profiling configuration in your project's `Cargo.toml`.

```toml
[profile.profiling]
inherits = "release"
debug = 2
strip = false
```

Then run the application with that profile.

```sh
cargo hotlap --profile profiling cpu -- --tui
```

`--profile profiling` requires this profile to exist in `Cargo.toml` (it
inherits the release settings); Cargo fails if it is not defined.
`debug = true` is equivalent to `debug = 2`. Hot Lap warns when a
non-development build lacks debug information.

### Select a target

```sh
cargo hotlap memory --example demo --out hotlap-runs/example-heap
cargo hotlap cpu --test integration --out hotlap-runs/integration -- --nocapture
cargo hotlap cpu --bench throughput --out hotlap-runs/benchmark
```

Use the target names from your project.

| Selection | Options |
| --- | --- |
| Package and manifest | `-p`, `--package`, `--manifest-path` |
| Binary or example | `--bin`, `-b`, `--example` |
| Test | `--test`, `--unit-test`, `--unit-test-kind` |
| Benchmark | `--bench`, `--unit-bench` |
| Features | `-F`, `--features`, `--no-default-features` |
| Build configuration | `--release`, `--dev`, `--profile`, `--target` |

`cargo hotlap` supports the same profiling kinds as `hotlap`. It builds
and launches a target. Use `hotlap cpu --pid` to sample an existing process.

## Attach to a running process

For a service that is already running, sample its CPU activity while you
send it representative work.

```sh
hotlap cpu --pid 1234 --duration-secs 30 --out hotlap-runs/service
hotlap analyze hotlap-runs/service top --self
```

Replace `1234` with the process ID. CPU attachment is available on Linux
and macOS, subject to host permissions.

Linux also supports specific thread IDs and the threads present in a
process when Hot Lap enumerates `/proc/<pid>/task`.

```sh
hotlap cpu --tid 1234,1235 --duration-secs 30 --out hotlap-runs/threads
hotlap cpu --threads-of-pid 1234 --duration-secs 30 --out hotlap-runs/process-threads
```

Linux also supports attaching `heaptrack` to a running process by PID:

```sh
hotlap memory --pid 1234 --duration-secs 30 --out hotlap-runs/service-heap
```

Linux memory attach requires `gdb` on `PATH`, ptrace access (typically
`/proc/sys/kernel/yama/ptrace_scope = 0` or matching ptrace capability),
`zstd` (preferred) or `gzip`, and a target dynamically linked against `libc`
and `libdl`. It accounts only for allocations inside the attach window
(pre-attach allocations are excluded), leaves `libheaptrack_inject.so` loaded
until the target exits, and carries upstream `heaptrack` runtime-attach
instability risk on detach. `--tid` and `--threads-of-pid` remain CPU-only.

Syscall, off-CPU, OS-thread async, and macOS memory profiling require a
launched command. Tokio task profiling also supports attaching to an existing
`console-subscriber` endpoint with `hotlap async --tokio-console-addr <URI>`.

`--duration-secs` defaults to 3,600 seconds. It limits CPU attachment,
Linux memory attachment, Linux `bpftrace` recordings, and async task and dual
captures. For a launched CPU workload, arrange for the program itself to
finish after the work you want to measure.

## Read a saved capture

A completed capture includes a manifest, summaries, logs, and the native
recording. The exact files depend on the recorder.

| File | Contents |
| --- | --- |
| `run.json` | Command, target, platform, recorder, requested settings, available native measurement metadata, exit status, diagnostics, and artifact paths |
| `capture.json` | Multi-collector capture record (schema v1): per-series quantity, unit, method, source, time window, clock domain, process lifetime, execution unit, stack, uncertainty, coverage, and observations |
| `summary.txt` | Human-readable results for the selected measurement |
| `summary.json` | Structured results for scripts and further analysis |
| `flamegraph.svg` | Interactive flamegraph for CPU profiles and available stack-attributed waits |
| `stacks.folded` | Weighted stacks used to produce a flamegraph |
| `profile.raw.*` | Native recorder data and exports |
| `command.txt` | Recorded command or attachment information |
| `stdout.log`, `stderr.log` | Captured output from the recording |
| `tool-errors.log` | Recorder diagnostics and warnings |

`--name` adds a label to the manifest. Use `--out` to choose where the
recording is stored.

A recording can contain useful evidence even when the workload exits
unsuccessfully. Check the command's exit status, the manifest, and the logs
before treating a profile as a successful run. If setup or recording fails,
some artifacts may be missing.

Review logs and raw traces before sharing them. They can contain program
arguments, output, file paths, symbol names, and other application data.

### Check the quality of a CPU profile

Before optimizing a hotspot, check that the recording covers the work you
intended to measure.

- Confirm that you sampled the process and threads doing the work. A build
  tool, shell, or test runner may launch other processes.
- Check the number of samples, the recorded time span, and the available
  thread activity. A short or mostly idle capture can be misleading.
- Look for unresolved symbols, missing stacks, and recorder losses. Keep
  the matching executable and debug information when you need to process
  the recording again.
- Check `measurement` in `run.json` where available. Linux `perf` events
  and macOS `xctrace` templates can assign different meanings to sample
  weights.

Linux CPU summaries report lost records, lost samples, and BPF
dropped-sample payloads separately. These counters can overlap. Adding them
can overstate the number of lost observations.

A recording's sample span and accumulated thread time measure different
things from end-to-end elapsed time.

### Analyze a flamegraph

`hotlap analyze` reads recorded folded stacks directly from a run directory
or a folded file such as `stacks.folded`, and prefers those source stacks over
a rendered flamegraph. An Inferno SVG is still accepted as a legacy fallback,
but pruned SVGs can omit narrow frames and lack exact recursion counts, sample
order, timestamps, and recorder loss metadata.

For a multi-lane capture, select one measurement with `--lane` (for example
`tasks_busy`, `tasks_scheduled`, `stitched_os_threads`, or `os_threads`). A
diff uses the same lane in both captures.

```sh
hotlap analyze hotlap-runs/before
hotlap analyze hotlap-runs/before top --limit 20
hotlap analyze hotlap-runs/before top --self --min-percent 0.5
hotlap analyze hotlap-runs/before search parse
hotlap analyze hotlap-runs/before syscalls
hotlap analyze hotlap-runs/before summary
hotlap analyze stacks.folded top --self
hotlap analyze before.svg diff after.svg --self
```

| Mode | Interpretation |
| --- | --- |
| `top` | Inclusive coverage, including work in callees. Rows can overlap. |
| `top --self` | Exact leaf-frame coverage from recorded folded stacks. Frames pruned from a legacy SVG fallback cannot be recovered. |
| `search` | Case-insensitive substring search over function names. Supports `--self`. |
| `syscalls` | Coverage of recognized syscall frames in the flamegraph. Use `hotlap latency` to measure syscall durations. |
| `summary` | Exclusive categories that partition the recorded weight. |
| `diff` | Percentage-point changes between two matched recordings. Rejects incompatible units, quantities, or scopes. Supports `--self`. |

Use `--limit` to control the number of rows and `--min-percent` to filter
small entries. Text reports for `top`, `search`, `syscalls`, and `diff` print
an explicit empty-state notice when filters match no rows. For captures without
a flamegraph, read the measurement summary instead.

```sh
hotlap plumbing summarize hotlap-runs/heap
```

You can define your own categories for a full report or category summary
with `--categories rules.json`.

```json
[
  { "name": "Parsing", "contains": ["parse_record", "decode_field"] },
  { "name": "Storage", "contains": ["write_batch", "flush_page"] }
]
```

Rules use case-insensitive substring matching. The first matching rule
wins, followed by the built-in categories for unmatched frames.

```sh
hotlap analyze hotlap-runs/before summary --categories rules.json
```

## Use Hot Lap from scripts and coding agents

The command-line tools can return structured results on stdout. A script
or coding agent can inspect a saved recording without running the workload
again.

```sh
hotlap cpu --json --out hotlap-runs/automated -- ./indexer data/ > manifest.json
hotlap analyze hotlap-runs/automated top --self --limit 10 --json > hotspots.json
hotlap plumbing summarize hotlap-runs/automated --json > summary.json
hotlap analyze hotlap-runs/before diff hotlap-runs/after --self --json > changes.json
```

Profiling with `--json` returns the run manifest. Non-JSON captures print a
short completion summary (including a runnable `Next:` command) on stderr.
Analysis and summary commands return their respective reports.

Unsupported flags, attach targets, endpoints, and platform/mode combinations
are validated before Cargo builds or modifies an existing `--out` directory.
Non-JSON failures print an `error:` line with stage and message plus a `hint:`
remedy on stderr.

For a useful investigation, start with the manifest to establish what ran
and how it was measured. Inspect the summary for coverage and missing
evidence, then use the ranked functions and flamegraph to investigate a
specific operation.

When a JSON command reports a CLI or execution error, its failure response
has this shape.

```json
{
  "status": "failed",
  "error": "Description of the failure",
  "reason": "missing_input",
  "stage": "preflight",
  "exit_code": 1
}
```

Check the process exit status as well. A completed capture can return a
manifest and a nonzero exit status when the workload fails.

## Platform requirements

Hot Lap selects the recorder for the requested measurement and operating
system. Install the required host tools and make them available in your
environment before recording.

| Measurement | Linux | macOS |
| --- | --- | --- |
| CPU | `perf` | Xcode `xctrace`, CPU Profiler |
| Memory | `heaptrack`, `heaptrack_print` (`gdb` and `zstd`/`gzip` for `--pid`) | `leaks`, `malloc_history` |
| System calls | `strace` | Xcode `xctrace`, System Trace |
| Off-CPU (and `async` OS-thread fallback) | `perf sched` or `bpftrace` | Xcode `xctrace`, System Trace |
| Async (Tokio tasks) | Default `hstl` backend with `crates/hotlap-tokio` (stable, zero `RUSTFLAGS`); optional `tracing` or `runtime-hooks` (`--cfg tokio_unstable`); optional `--features tokio-console` with `console-subscriber` and `--cfg tokio_unstable`. `--with-os-threads` also needs `bpftrace` | Same as Linux; `--with-os-threads` uses Xcode `xctrace` System Trace and stitches task labels into `stacks.stitched.folded` |

### Linux

- CPU sampling requires access to the requested performance events. Kernel
  settings and container restrictions can limit access.
- `strace` needs permission to trace the workload.
- `perf sched` needs scheduler tracepoint access. `bpftrace` needs the
  corresponding eBPF and tracepoint permissions.
- Hot Lap processes completed `perf.data` recordings directly. It unwinds,
  resolves symbols, folds stacks, and renders flamegraphs without requiring
  an external `perf script` and Inferno pipeline.
- Symbol resolution uses Rust `addr2line` in process by default. The optional
  `--symbolizer addr2line` mode requires the `hotlap-addr2line` helper.

Linux CPU recording accepts `--frequency`, `--event`, `--call-graph`,
`--no-symbols`, and `--symbolizer`. The defaults are 997 Hz, the recorder's
default event, DWARF call graphs, and `rust-addr2line` symbolization.

### macOS

Select a full Xcode installation with `xcode-select` and allow the required
recording permissions. Outside the Nix development environment, verify the
toolchain first: `xcode-select -p` should point at a full Xcode, and
`xctrace version` should run on `PATH`.

`xctrace` uses the settings of its recording template. Linux-specific
sampling controls do not apply. CPU recordings preserve the native
template and weight unit in the manifest. Check the units before comparing
two captures.

Heap profiling uses Apple's allocation logging and captures a memory graph
at normal process exit. The target must allow library injection and
uncompacted allocation logging. Protected executables and some hardened
applications cannot be profiled this way.

Leave `MallocStackLogging` unset so Hot Lap can request the required
uncompacted history. Long heap recordings can consume substantial disk
space and memory. A process terminated before its exit capture may leave
no memory graph.

The memory recorder runs `leaks`, whose exit status is separate from the
workload's. `leaks` exits `1` when it finds leaks and `0` for a clean scan, so
a nonzero recorder status is not a failed workload. Check the workload's
`exit_status` in `run.json` or `capture.json`, and the reported leaks in
`summary.json`, to confirm the capture completed.

### Runtime and process coverage

You can launch programs written in different languages through `hotlap`.
The functions visible in a native profile depend on the executable,
runtime, symbols, and recorder.

For example, a native profile of a Java, Python, or Node.js process may
show the runtime's interpreter, JIT, allocator, or native libraries while
missing the application methods that caused the work.

Version 0.2.0 supports Tokio profiling through the native `hstl` backend
(`crates/hotlap-tokio`, including optional `tracing` and `runtime-hooks`) and
optional `tokio-console`, but does not integrate JVM, Python, or Node.js
runtime profilers or reconstruct an entire process tree across every recorder.
Check which process actually performs the work before interpreting a result.

## Work with existing recordings

The `plumbing` commands let you process saved data independently of
capture. Keep a completed `perf.data` file unchanged while Hot Lap reads it.

```sh
hotlap plumbing fold perf.data > stacks.folded
hotlap plumbing fold --no-count-periods perf.data > samples.folded
hotlap plumbing flamegraph perf.data -o cpu.svg
hotlap plumbing perf-script perf.data > perf.script
hotlap plumbing parse perf summary perf.data --limit 20
hotlap plumbing parse hstl summary profile.raw.task-stitch.hstl --json
hotlap analyze cpu.svg top --self
```

By default, folding uses the sample period as the weight. With
`--no-count-periods`, each sample contributes one.

For `perf.data` processing, use `--no-inline` to omit DWARF inline frames
or `--no-symbols` to skip symbol resolution.

You can also fold or render exported `xctrace` CPU XML without running
Xcode again. Supply the PID of the recorded process.

```sh
hotlap plumbing fold --xctrace-pid 1234 profile.raw.xctrace.xml > mac.folded
hotlap plumbing flamegraph --xctrace-pid 1234 profile.raw.xctrace.xml -o mac.svg
```

For a launched `xctrace` capture, the recorded PID is saved in
`xctrace-target.pid`.

## Performance

Hot Lap folds Linux `perf.data` directly on one thread. It scans records in
4 MiB windows with overlap and resolves ELF symbols and DWARF inline frames
in Rust by default. It skips the intermediate text stream and runs neither
`perf script` nor `inferno-collapse-perf`. The scanner avoids loading the
whole recording, but memory use also depends on symbols and distinct stacks.

The benchmarks used earlier release builds and saved recordings. The baseline
for text export was `perf script` alone. For folding it was
`perf script | inferno-collapse-perf`. The SVG rows include rendering on
both sides. Speedup is baseline wall time divided by Hot Lap wall time.

| Input (bytes) | Work and inline mode | Hot Lap | Baseline | Speedup | Hot Lap peak RSS (KiB) | Baseline peak RSS (KiB) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 390,376,668 | Text export, default | 6.080 s | 12.821 s | 2.11× | — | — |
| 390,376,668 | Fold, default | 2.627 s | 14.855 s | 5.65× | — | — |
| 390,376,668 | Fold + SVG, inline | 1.29 s | 14.95 s | 11.59× | 88,680 | 406,056 |
| 390,376,668 | Fold + SVG, no inline | 3.20 s | 35.59 s | 11.12× | 87,488 | 404,068 |
| 121,632,129,204 | Fold, default | 1,029.651 s | 6,085.565 s | 5.91× | 71,192 | 4,463,924 |

Default means no inline flag was passed. The smaller recording relied
heavily on symbol fallbacks. The first two rows show medians of ten warm-cache
runs each, with no RSS data. The SVG rows show medians of three alternating
pairs per mode on a later build with warm caches. Inline throughput including
rendering was 302.6 MB/s. Under load, no-inline times varied widely
(1.36–3.25 s for Hot Lap and 14.84–45.95 s for the baseline).

The larger recording exceeded RAM. Each path ran once without warmup.
Peak RSS is the largest individual child peak, with medians for the SVG
runs. Pipeline peaks are not summed. Folded output matched byte for byte
on these recordings.

On the 0.1.0 release build, a single `hotlap plumbing fold` pass
over that same 121,632,129,204-byte recording completed in 402.83 s
(301.9 MB/s) with 78.8 MiB peak RSS—15.1× faster than the earlier
6,085.565 s `perf script | inferno-collapse-perf` baseline (not re-run
alongside the 0.1.0 pass). Timings exclude capture and depend on the
workload.

## Command reference

`hotlap profile` defaults to CPU sampling. The `--kind` form and the
corresponding top-level commands select the same profiling workflows.
`heap` is an alias for `memory`, and `syscalls` is an alias for `latency`.

The angle brackets below denote arguments to replace with your own command
or file.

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

```sh
hotlap cpu -- <command...>
hotlap memory -- <command...>
hotlap heap -- <command...>
hotlap offcpu -- <command...>
hotlap latency -- <command...>
hotlap syscalls -- <command...>
hotlap async -- <command...>
```

Low-level processing commands:

```sh
hotlap plumbing fold <perf.data>
hotlap plumbing flamegraph <perf.data> -o cpu.svg
hotlap plumbing perf-script <perf.data>
hotlap plumbing summarize <artifact-dir>
hotlap plumbing summarize <stitch.hstl>
hotlap plumbing parse perf summary <perf.data>
hotlap plumbing parse hstl summary <stitch.hstl>
hotlap plumbing parse flamegraph summary <flamegraph.svg>
hotlap plumbing parse flamegraph top <flamegraph.svg>
hotlap plumbing parse flamegraph search <flamegraph.svg> <pattern>
hotlap plumbing parse flamegraph syscalls <flamegraph.svg>
hotlap plumbing parse flamegraph diff <before.svg> <after.svg>
```

For the available flags on a particular command, use its help output.

```sh
hotlap --help
hotlap cpu --help
hotlap analyze --help
cargo hotlap --help
```

## Roadmap

The goal is to help a developer or coding agent start with an unfamiliar
application, find an expensive operation, inspect the evidence behind it,
and verify whether a change made the program faster and what it cost.

The following capabilities are planned beyond 0.2.0.

- **A more complete first recording.** Detect which measurements the host
  supports, combine compatible measurements in one application run, and
  follow work across processes and threads.
- **Application-level runtime profiling.** Use runtime-specific tools to
  identify application methods and source locations, starting with the JVM,
  Python, and Node.js.
- **Explanations backed by evidence.** Connect hotspots, allocation churn,
  scheduling delays, I/O, and startup costs to the observations that support
  each finding. Make missing data and uncertainty visible.
- **Repeatable comparisons.** Record baselines, measure variation and
  profiling overhead, compare equivalent workloads, and report resource
  tradeoffs.
- **Shared investigations.** Reopen portable recordings in an interactive
  report and let local coding agents query the same evidence through MCP.
- **Regression detection.** Compare Git revisions, locate the change that
  introduced a slowdown, and check performance budgets in CI.
- **Remote and intermittent problems.** Collect and compare recordings
  across hosts and preserve recent activity when a stall occurs.

These are development goals. The commands documented above describe the
current 0.2.0 interface.

## Installing from source and Nix

From a checkout of [Hot Lap](https://github.com/mjc/hotlap):

```sh
cargo install --path . --locked
```

To install directly from the Git repository, name the binaries you want. The
`hotlap` crate provides both `hotlap` and `cargo-hotlap`:

```sh
cargo install --git https://github.com/mjc/hotlap --bin hotlap --bin cargo-hotlap hotlap
```

For only the main executable, use `cargo install --git https://github.com/mjc/hotlap --bin hotlap hotlap`.

The Nix flake provides packages for `x86_64-linux`, `aarch64-linux`,
`x86_64-darwin`, and `aarch64-darwin`.

```sh
nix run github:mjc/hotlap -- --help
```

From a local checkout:

```sh
nix build .#
nix run .# -- --help
```

The default package includes both executables. The separate
`hotlap-addr2line` package provides the optional GNU symbolizer helper.

To add Hot Lap to a `devenv` project, declare the input in `devenv.yaml`.

```yaml
inputs:
  hotlap:
    url: github:mjc/hotlap
```

Add the package in `devenv.nix`.

```nix
{ pkgs, inputs, ... }:
{
  packages = [ inputs.hotlap.packages.${pkgs.system}.default ];
}
```

Make the native recording tools available separately for the measurements
you plan to use.

## Development

From a source checkout, enter the development environment and run the full
test suite.

```sh
devenv shell
cargo nextest run
```

The repository also includes `scripts/hotlap-bench` for performance
measurements and `scripts/check-native-parity` for comparisons against
native profiling tools.

The pre-commit hook runs formatting, Clippy, the test suite, a release
build of `hotlap`, native parity checks, and `nix flake check --no-build`.

Native checks require the host's recording tools and permissions. Linux
checks compare `perf` processing and flamegraph output. On Darwin, the
contributor parity gates are `nix flake check --no-build` and a fresh macOS
heap parity capture.

## Changelog

See [CHANGELOG.md](CHANGELOG.md) for `hotlap` release notes and
[crates/hotlap-tokio/CHANGELOG.md](https://github.com/mjc/hotlap/blob/main/crates/hotlap-tokio/CHANGELOG.md) for
`hotlap-tokio`.

## License

Hot Lap is available under either the [Apache License 2.0](LICENSE-APACHE)
or the [MIT License](LICENSE-MIT), at your option.

Third-party components retain their respective licenses and notices. See
the [GNU helper documentation](vendor/binutils-provider/README.md) and
[upstream notices](vendor/binutils-provider/licenses/upstream-notices.txt)
for the optional GNU symbolizer.
