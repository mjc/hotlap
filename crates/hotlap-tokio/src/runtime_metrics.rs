//! Stable Tokio runtime metrics sampling into a JSONL file.
//!
//! Every line is one [`RuntimeMetricsSnapshot`] encoded as
//! `{"schema_version":1,"unix_ns":...,"num_workers":...,"num_alive_tasks":...,
//! "global_queue_depth":...,"workers":[...]}`, with optional `"runtime_id"`
//! and `"runtime_name"` tags when multiple Tokio runtimes share one recorder.
//! Only stable `tokio::runtime::RuntimeMetrics` accessors are used, so no
//! `--cfg tokio_unstable` build is required.
//!
//! Set `HOTLAP_RUNTIME_METRICS_LOG` to a file path and call
//! [`RuntimeMetricsRecorder::from_env`] to enable a recorder. One recorder can
//! track multiple runtimes in the same process through a single shared
//! `hotlap-rt-metrics` sampler thread.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
#[cfg(feature = "runtime-metrics")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "runtime-metrics")]
use tokio::runtime::{Handle, RuntimeMetrics};

const SAMPLER_THREAD_NAME: &str = "hotlap-rt-metrics";
const LOCK_POISONED: &str = "runtime metrics writer lock poisoned";
const MIN_SAMPLER_INTERVAL: Duration = Duration::from_millis(1);
const SAMPLER_THREAD_PANICKED: &str = "runtime metrics sampler thread panicked";

/// Per-worker counters from a runtime or registered thread pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerMetricsSnapshot {
    /// Worker index, stable for the lifetime of the runtime.
    pub worker: usize,
    /// Total time the worker spent busy, or `None` when the target cannot
    /// provide 64-bit atomics.
    pub total_busy_ns: Option<u64>,
    /// Times the worker parked, or `None` when unavailable.
    pub park_count: Option<u64>,
    /// Times the worker parked and unparked, or `None` when unavailable.
    pub park_unpark_count: Option<u64>,
}

impl WorkerMetricsSnapshot {
    #[cfg(target_has_atomic = "64")]
    #[cfg(feature = "runtime-metrics")]
    fn capture(metrics: &RuntimeMetrics, worker: usize) -> Self {
        let total_busy_ns = u64::try_from(metrics.worker_total_busy_duration(worker).as_nanos())
            .unwrap_or(u64::MAX);
        Self {
            worker,
            total_busy_ns: Some(total_busy_ns),
            park_count: Some(metrics.worker_park_count(worker)),
            park_unpark_count: Some(metrics.worker_park_unpark_count(worker)),
        }
    }

    #[cfg(not(target_has_atomic = "64"))]
    #[cfg(feature = "runtime-metrics")]
    fn capture(metrics: &RuntimeMetrics, worker: usize) -> Self {
        let _ = metrics;
        Self {
            worker,
            total_busy_ns: None,
            park_count: None,
            park_unpark_count: None,
        }
    }

    fn write_json(&self, line: &mut String) {
        line.push_str("{\"worker\":");
        line.push_str(&self.worker.to_string());
        line.push_str(",\"total_busy_ns\":");
        push_optional_u64(line, self.total_busy_ns);
        line.push_str(",\"park_count\":");
        push_optional_u64(line, self.park_count);
        line.push_str(",\"park_unpark_count\":");
        push_optional_u64(line, self.park_unpark_count);
        line.push('}');
    }
}

/// One point-in-time sample of a runtime or thread pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeMetricsSnapshot {
    /// Wall-clock timestamp in nanoseconds since the Unix epoch.
    pub unix_ns: u128,
    /// String form of `tokio::runtime::Id` when captured from a runtime handle.
    pub runtime_id: Option<String>,
    /// Optional caller-supplied label identifying the runtime.
    pub runtime_name: Option<String>,
    /// Number of worker threads in the runtime.
    pub num_workers: usize,
    /// Tasks currently alive on the runtime. Rayon counts instrumented work only.
    pub num_alive_tasks: usize,
    /// Tasks waiting in the global scheduler queue. Rayon reports only pending external submissions.
    pub global_queue_depth: usize,
    /// Per-worker counters, ordered by worker index.
    pub workers: Vec<WorkerMetricsSnapshot>,
}

impl RuntimeMetricsSnapshot {
    /// Encodes the snapshot as one JSONL line without a trailing newline.
    #[must_use]
    pub fn to_json_line(&self) -> String {
        let mut line = String::with_capacity(160 + self.workers.len() * 96);
        line.push_str("{\"schema_version\":1,\"unix_ns\":");
        line.push_str(&self.unix_ns.to_string());
        if let Some(runtime_id) = &self.runtime_id {
            line.push_str(",\"runtime_id\":");
            push_json_string(&mut line, runtime_id);
        }
        if let Some(runtime_name) = &self.runtime_name {
            line.push_str(",\"runtime_name\":");
            push_json_string(&mut line, runtime_name);
        }
        line.push_str(",\"num_workers\":");
        line.push_str(&self.num_workers.to_string());
        line.push_str(",\"num_alive_tasks\":");
        line.push_str(&self.num_alive_tasks.to_string());
        line.push_str(",\"global_queue_depth\":");
        line.push_str(&self.global_queue_depth.to_string());
        line.push_str(",\"workers\":[");
        for (index, worker) in self.workers.iter().enumerate() {
            if index > 0 {
                line.push(',');
            }
            worker.write_json(&mut line);
        }
        line.push_str("]}");
        line
    }
}

/// Appends snapshots from one or more runtimes or thread pools to a JSONL file.
pub struct RuntimeMetricsRecorder {
    path: PathBuf,
    sampler: Arc<SharedSampler>,
}

impl RuntimeMetricsRecorder {
    /// Creates a recorder from `HOTLAP_RUNTIME_METRICS_LOG`.
    ///
    /// Returns `Ok(None)` when the variable is unset or empty.
    ///
    /// # Errors
    ///
    /// Returns an error when the configured log file cannot be created.
    pub fn from_env() -> io::Result<Option<Self>> {
        match std::env::var_os(super::RUNTIME_METRICS_LOG_ENV) {
            Some(path) if !path.is_empty() => Self::to_path(path).map(Some),
            _ => Ok(None),
        }
    }

    /// Creates a recorder that writes to `path`, creating parent directories.
    ///
    /// # Errors
    ///
    /// Returns an error when a parent directory or the file cannot be created.
    pub fn to_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(&path)?;
        Ok(Self {
            path,
            sampler: Arc::new(SharedSampler::new(BufWriter::new(file))),
        })
    }

    /// Returns the log file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(feature = "runtime-metrics")]
    /// Samples the runtime behind `handle` without writing it anywhere.
    #[must_use]
    pub fn capture_snapshot(handle: &Handle) -> RuntimeMetricsSnapshot {
        capture_snapshot_with_identity(handle, Some(handle.id().to_string()), None)
    }

    /// Samples the runtime behind `handle` with an optional label without writing it anywhere.
    #[must_use]
    #[cfg(feature = "runtime-metrics")]
    pub fn capture_named_snapshot(handle: &Handle, name: &str) -> RuntimeMetricsSnapshot {
        capture_snapshot_with_identity(
            handle,
            Some(handle.id().to_string()),
            normalize_runtime_name(name),
        )
    }

    /// Samples the runtime and appends the snapshot as one JSONL line.
    ///
    /// Multiple runtimes in the same process may write to the same recorder;
    /// each line carries `runtime_id` so readers can group them without worker
    /// index collisions.
    ///
    /// # Errors
    ///
    /// Returns an error when the log file cannot be written or flushed.
    #[cfg(feature = "runtime-metrics")]
    pub fn record_snapshot(&self, handle: &Handle) -> io::Result<RuntimeMetricsSnapshot> {
        let snapshot = Self::capture_snapshot(handle);
        write_snapshot(&self.sampler.writer, &snapshot)?;
        Ok(snapshot)
    }

    /// Samples the runtime with a human-readable `name` and appends the
    /// snapshot as one JSONL line.
    ///
    /// Empty names are omitted from the JSONL output.
    ///
    /// # Errors
    ///
    /// Returns an error when the log file cannot be written or flushed.
    #[cfg(feature = "runtime-metrics")]
    pub fn record_named_snapshot(
        &self,
        handle: &Handle,
        name: &str,
    ) -> io::Result<RuntimeMetricsSnapshot> {
        let snapshot = Self::capture_named_snapshot(handle, name);
        write_snapshot(&self.sampler.writer, &snapshot)?;
        Ok(snapshot)
    }

    /// Records an initial snapshot, then samples every `interval` on the
    /// recorder's shared OS thread (`hotlap-rt-metrics`) until the returned
    /// guard is finished or dropped.
    ///
    /// Multiple runtimes may register with the same recorder simultaneously;
    /// they share one background thread and emit snapshots tagged with each
    /// runtime's `runtime_id`.
    ///
    /// The sampling thread waits on a condition variable instead of occupying
    /// a Tokio worker. `interval` is clamped to at least one millisecond, so
    /// `Duration::ZERO` becomes `1ms` and the sampler thread never busy-loops
    /// at 100% CPU.
    ///
    /// The first error from the initial snapshot write, the sampler thread's
    /// writes, thread spawn, or thread join is retained and returned by
    /// [`RuntimeMetricsGuard::finish`]. Call `finish()` explicitly so write
    /// errors are never missed on `Drop`. If the thread cannot be spawned, the
    /// guard still records a final snapshot when it finishes.
    #[must_use]
    #[cfg(feature = "runtime-metrics")]
    pub fn spawn_sampler(&self, handle: Handle, interval: Duration) -> RuntimeMetricsGuard {
        self.spawn_sampler_inner(handle, None, interval)
    }

    /// Same as [`Self::spawn_sampler`], tagging every snapshot emitted for this
    /// registration with `runtime_name` (when non-empty).
    #[must_use]
    #[cfg(feature = "runtime-metrics")]
    pub fn spawn_named_sampler(
        &self,
        handle: Handle,
        name: impl Into<String>,
        interval: Duration,
    ) -> RuntimeMetricsGuard {
        self.spawn_sampler_inner(handle, normalize_runtime_name(&name.into()), interval)
    }

    #[cfg(feature = "runtime-metrics")]
    fn spawn_sampler_inner(
        &self,
        handle: Handle,
        runtime_name: Option<String>,
        interval: Duration,
    ) -> RuntimeMetricsGuard {
        let runtime_id = handle.id().to_string();
        self.sample_with(interval, move || {
            capture_snapshot_with_identity(&handle, Some(runtime_id.clone()), runtime_name.clone())
        })
    }

    /// Samples a synchronous metrics source on the same thread as other registrations.
    /// The source must be quick and must not block on work in the observed pool.
    #[must_use]
    pub fn sample_with(
        &self,
        interval: Duration,
        capture: impl Fn() -> RuntimeMetricsSnapshot + Send + Sync + 'static,
    ) -> RuntimeMetricsGuard {
        let capture: SnapshotSource = Arc::new(capture);
        let first_error = Arc::new(Mutex::new(None));
        if let Err(err) = self.write(&capture()) {
            record_first_error(&first_error, &err);
        }
        let token = self.sampler.register(
            Arc::clone(&capture),
            interval.max(MIN_SAMPLER_INTERVAL),
            Arc::clone(&first_error),
        );
        if let Err(err) = &token {
            record_first_error(&first_error, err);
        }
        RuntimeMetricsGuard {
            token: token.ok(),
            capture,
            sampler: Arc::clone(&self.sampler),
            first_error,
            finished: false,
        }
    }

    /// Appends one observation to the shared log.
    ///
    /// # Errors
    /// Returns any writer or flush failure.
    pub fn write(&self, snapshot: &RuntimeMetricsSnapshot) -> io::Result<()> {
        write_snapshot(&self.sampler.writer, snapshot)
    }

    /// Flushes buffered JSONL lines to disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the buffered writer cannot be flushed.
    pub fn flush(&self) -> io::Result<()> {
        flush_writer(&self.sampler.writer)
    }
}

type SnapshotSource = Arc<dyn Fn() -> RuntimeMetricsSnapshot + Send + Sync>;

/// Keeps a registered runtime active on a recorder's shared metrics sampler.
pub struct RuntimeMetricsGuard {
    token: Option<u64>,
    capture: SnapshotSource,
    sampler: Arc<SharedSampler>,
    first_error: Arc<Mutex<Option<io::Error>>>,
    finished: bool,
}

impl RuntimeMetricsGuard {
    /// Unregisters this runtime, waits for any in-flight sample for it to
    /// finish (joining the shared sampler thread if this was the last active
    /// runtime), records a final snapshot, and flushes the log.
    ///
    /// # Errors
    ///
    /// Returns the first error recorded for this runtime by the sampler thread,
    /// the initial snapshot write, thread spawn, thread join, the final
    /// snapshot write, or the final flush.
    pub fn finish(mut self) -> io::Result<()> {
        let already_finished = self.finished;
        self.finished = true;
        if !already_finished {
            self.unregister_and_maybe_join();
            let final_snapshot = (self.capture)();
            if let Err(err) = write_snapshot(&self.sampler.writer, &final_snapshot) {
                record_first_error(&self.first_error, &err);
            }
            if let Err(err) = flush_writer(&self.sampler.writer) {
                record_first_error(&self.first_error, &err);
            }
        }
        take_first_error(&self.first_error)
    }

    fn unregister_and_maybe_join(&mut self) {
        let Some(token) = self.token.take() else {
            return;
        };
        if let Some(thread) = self.sampler.unregister(token)
            && let Err(payload) = thread.join()
        {
            let message = panic_message(payload.as_ref());
            record_first_error(&self.first_error, &io::Error::other(message));
        }
    }
}

impl Drop for RuntimeMetricsGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.unregister_and_maybe_join();
        let final_snapshot = (self.capture)();
        let _ = write_snapshot(&self.sampler.writer, &final_snapshot);
        let _ = flush_writer(&self.sampler.writer);
    }
}

struct RuntimeEntry {
    token: u64,
    capture: SnapshotSource,
    interval: Duration,
    next_due: Instant,
    first_error: Arc<Mutex<Option<io::Error>>>,
}

struct DueEntry {
    token: u64,
    capture: SnapshotSource,
    first_error: Arc<Mutex<Option<io::Error>>>,
}

struct SamplerInner {
    entries: Vec<RuntimeEntry>,
    in_flight: Vec<u64>,
    next_token: u64,
    active_generation: u64,
    thread: Option<JoinHandle<()>>,
}

struct SharedSampler {
    writer: Mutex<BufWriter<File>>,
    inner: Mutex<SamplerInner>,
    cv: Condvar,
}

impl SharedSampler {
    fn new(writer: BufWriter<File>) -> Self {
        Self {
            writer: Mutex::new(writer),
            inner: Mutex::new(SamplerInner {
                entries: Vec::new(),
                in_flight: Vec::new(),
                next_token: 1,
                active_generation: 0,
                thread: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn register(
        self: &Arc<Self>,
        capture: SnapshotSource,
        interval: Duration,
        first_error: Arc<Mutex<Option<io::Error>>>,
    ) -> io::Result<u64> {
        let next_due = Instant::now().checked_add(interval).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "sampler interval is too large")
        })?;
        let mut inner = lock_unpoisoned(&self.inner);
        let token = inner.next_token;
        inner.next_token = inner.next_token.wrapping_add(1);
        inner.entries.push(RuntimeEntry {
            token,
            capture,
            interval,
            next_due,
            first_error,
        });
        if inner.thread.is_none() {
            let generation = inner.active_generation.wrapping_add(1);
            let sampler = Arc::clone(self);
            match thread::Builder::new()
                .name(SAMPLER_THREAD_NAME.to_owned())
                .spawn(move || run_sampler(&sampler, generation))
            {
                Ok(thread) => {
                    inner.active_generation = generation;
                    inner.thread = Some(thread);
                }
                Err(err) => {
                    inner.entries.retain(|entry| entry.token != token);
                    return Err(err);
                }
            }
        }
        self.cv.notify_all();
        Ok(token)
    }

    fn unregister(&self, token: u64) -> Option<JoinHandle<()>> {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.entries.retain(|entry| entry.token != token);
        while inner.in_flight.contains(&token) {
            inner = match self.cv.wait(inner) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        let retiring = if inner.entries.is_empty() {
            inner.active_generation = inner.active_generation.wrapping_add(1);
            inner.thread.take()
        } else {
            None
        };
        self.cv.notify_all();
        retiring
    }
}

struct InFlightGuard<'a> {
    sampler: &'a SharedSampler,
    tokens: Vec<u64>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut inner = lock_unpoisoned(&self.sampler.inner);
        for token in &self.tokens {
            if let Some(pos) = inner.in_flight.iter().position(|t| t == token) {
                inner.in_flight.swap_remove(pos);
            }
        }
        self.sampler.cv.notify_all();
    }
}

fn run_sampler(sampler: &Arc<SharedSampler>, generation: u64) {
    loop {
        let now = Instant::now();
        let due_batch: Vec<DueEntry> = {
            let mut inner = lock_unpoisoned(&sampler.inner);
            if inner.active_generation != generation {
                break;
            }
            let Some(earliest) = inner.entries.iter().map(|entry| entry.next_due).min() else {
                break;
            };
            if earliest > now {
                let wait = earliest.saturating_duration_since(now);
                let _ = sampler.cv.wait_timeout(inner, wait);
                continue;
            }
            let mut batch = Vec::new();
            let SamplerInner {
                entries, in_flight, ..
            } = &mut *inner;
            entries.retain_mut(|entry| {
                if entry.next_due > now {
                    return true;
                }
                let Some(next_due) = now.checked_add(entry.interval) else {
                    record_first_error(
                        &entry.first_error,
                        &io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "sampler interval is too large",
                        ),
                    );
                    return false;
                };
                // Advance from `now` so a stalled process does not burst catch-up lines.
                entry.next_due = next_due;
                in_flight.push(entry.token);
                batch.push(DueEntry {
                    token: entry.token,
                    capture: Arc::clone(&entry.capture),
                    first_error: Arc::clone(&entry.first_error),
                });
                true
            });
            if batch.is_empty() {
                continue;
            }
            batch
        };
        let _in_flight = InFlightGuard {
            sampler,
            tokens: due_batch.iter().map(|item| item.token).collect(),
        };
        let snapshots: Vec<RuntimeMetricsSnapshot> =
            due_batch.iter().map(|item| (item.capture)()).collect();
        match writer_lock(&sampler.writer) {
            Ok(mut writer) => {
                let mut write_failed = false;
                for (item, snapshot) in due_batch.iter().zip(&snapshots) {
                    if let Err(err) = write_snapshot_locked(&mut writer, snapshot) {
                        record_first_error(&item.first_error, &err);
                        write_failed = true;
                    }
                }
                if !write_failed && let Err(err) = writer.flush() {
                    for item in &due_batch {
                        record_first_error(&item.first_error, &err);
                    }
                }
            }
            Err(err) => {
                for item in &due_batch {
                    record_first_error(&item.first_error, &err);
                }
            }
        }
    }
}

#[cfg(feature = "runtime-metrics")]
fn capture_snapshot_with_identity(
    handle: &Handle,
    runtime_id: Option<String>,
    runtime_name: Option<String>,
) -> RuntimeMetricsSnapshot {
    let metrics = handle.metrics();
    let num_workers = metrics.num_workers();
    let mut workers = Vec::with_capacity(num_workers);
    for worker in 0..num_workers {
        workers.push(WorkerMetricsSnapshot::capture(&metrics, worker));
    }
    RuntimeMetricsSnapshot {
        unix_ns: unix_nanos(),
        runtime_id,
        runtime_name,
        num_workers,
        num_alive_tasks: metrics.num_alive_tasks(),
        global_queue_depth: metrics.global_queue_depth(),
        workers,
    }
}

#[cfg(feature = "runtime-metrics")]
fn normalize_runtime_name(name: &str) -> Option<String> {
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

fn write_snapshot(
    writer: &Mutex<BufWriter<File>>,
    snapshot: &RuntimeMetricsSnapshot,
) -> io::Result<()> {
    let mut writer = writer_lock(writer)?;
    write_snapshot_locked(&mut writer, snapshot)?;
    writer.flush()
}

fn write_snapshot_locked(
    writer: &mut BufWriter<File>,
    snapshot: &RuntimeMetricsSnapshot,
) -> io::Result<()> {
    writer.write_all(snapshot.to_json_line().as_bytes())?;
    writer.write_all(b"\n")
}

fn flush_writer(writer: &Mutex<BufWriter<File>>) -> io::Result<()> {
    writer_lock(writer)?.flush()
}

fn writer_lock(writer: &Mutex<BufWriter<File>>) -> io::Result<MutexGuard<'_, BufWriter<File>>> {
    writer.lock().map_err(|_| io::Error::other(LOCK_POISONED))
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn record_first_error(slot: &Mutex<Option<io::Error>>, err: &io::Error) {
    let mut slot = lock_unpoisoned(slot);
    if slot.is_none() {
        *slot = Some(err.raw_os_error().map_or_else(
            || io::Error::new(err.kind(), err.to_string()),
            io::Error::from_raw_os_error,
        ));
    }
}

fn take_first_error(slot: &Mutex<Option<io::Error>>) -> io::Result<()> {
    let mut slot = lock_unpoisoned(slot);
    slot.take().map_or(Ok(()), Err)
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        SAMPLER_THREAD_PANICKED.to_owned()
    }
}

fn push_optional_u64(line: &mut String, value: Option<u64>) {
    match value {
        Some(value) => line.push_str(&value.to_string()),
        None => line.push_str("null"),
    }
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(feature = "runtime-metrics")]
fn unix_nanos() -> u128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos(),
        Err(_) => 0,
    }
}

#[cfg(all(test, feature = "runtime-metrics"))]
mod tests {
    use super::{
        RuntimeMetricsRecorder, RuntimeMetricsSnapshot, SharedSampler, WorkerMetricsSnapshot,
        unix_nanos,
    };
    use std::io::BufWriter;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn two_worker_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .expect("multi-thread runtime")
    }

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime")
    }

    fn temp_log_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "hotlap-rt-metrics-{label}-{}-{}.jsonl",
            std::process::id(),
            unix_nanos()
        ))
    }

    #[test]
    fn captures_snapshot_from_two_worker_runtime() {
        let runtime = two_worker_runtime();
        let snapshot = RuntimeMetricsRecorder::capture_snapshot(runtime.handle());
        assert_eq!(snapshot.num_workers, 2);
        assert_eq!(snapshot.workers.len(), 2);
        assert_eq!(
            snapshot.runtime_id.as_deref(),
            Some(runtime.handle().id().to_string().as_str())
        );
        assert_eq!(snapshot.runtime_name, None);
        assert!(snapshot.unix_ns > 0);
        for (index, worker) in snapshot.workers.iter().enumerate() {
            assert_eq!(worker.worker, index);
        }
        runtime.shutdown_background();
    }

    #[test]
    fn json_line_matches_reader_schema() {
        let snapshot = RuntimeMetricsSnapshot {
            unix_ns: 1_700_000_000_000_000_000,
            runtime_id: None,
            runtime_name: None,
            num_workers: 1,
            num_alive_tasks: 42,
            global_queue_depth: 3,
            workers: vec![WorkerMetricsSnapshot {
                worker: 0,
                total_busy_ns: Some(123_456),
                park_count: Some(10),
                park_unpark_count: Some(20),
            }],
        };
        assert_eq!(
            snapshot.to_json_line(),
            concat!(
                "{\"schema_version\":1,\"unix_ns\":1700000000000000000,",
                "\"num_workers\":1,\"num_alive_tasks\":42,\"global_queue_depth\":3,",
                "\"workers\":[{\"worker\":0,\"total_busy_ns\":123456,",
                "\"park_count\":10,\"park_unpark_count\":20}]}"
            )
        );
    }

    #[test]
    fn json_line_includes_escaped_runtime_identity() {
        let snapshot = RuntimeMetricsSnapshot {
            unix_ns: 123,
            runtime_id: Some("7".to_owned()),
            runtime_name: Some("worker \"a\"\n\\b\u{0007}".to_owned()),
            num_workers: 1,
            num_alive_tasks: 1,
            global_queue_depth: 0,
            workers: Vec::new(),
        };
        assert_eq!(
            snapshot.to_json_line(),
            concat!(
                "{\"schema_version\":1,\"unix_ns\":123,",
                "\"runtime_id\":\"7\",\"runtime_name\":\"worker \\\"a\\\"\\n\\\\b\\u0007\",",
                "\"num_workers\":1,\"num_alive_tasks\":1,\"global_queue_depth\":0,",
                "\"workers\":[]}"
            )
        );
    }

    #[test]
    fn json_line_writes_null_for_unavailable_worker_counters() {
        let snapshot = RuntimeMetricsSnapshot {
            unix_ns: 0,
            runtime_id: None,
            runtime_name: None,
            num_workers: 1,
            num_alive_tasks: 0,
            global_queue_depth: 0,
            workers: vec![WorkerMetricsSnapshot {
                worker: 0,
                total_busy_ns: None,
                park_count: None,
                park_unpark_count: None,
            }],
        };
        assert_eq!(
            snapshot.to_json_line(),
            concat!(
                "{\"schema_version\":1,\"unix_ns\":0,\"num_workers\":1,",
                "\"num_alive_tasks\":0,\"global_queue_depth\":0,\"workers\":[",
                "{\"worker\":0,\"total_busy_ns\":null,\"park_count\":null,",
                "\"park_unpark_count\":null}]}"
            )
        );
    }

    #[test]
    fn sampler_records_until_guard_finishes() {
        let path = temp_log_path("sampler");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let runtime = two_worker_runtime();
        let guard = recorder.spawn_sampler(runtime.handle().clone(), Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(20));
        guard.finish().expect("finish");

        let contents = std::fs::read_to_string(&path).expect("read log");
        let lines: Vec<&str> = contents.lines().collect();
        assert!(
            lines.len() >= 2,
            "expected initial and final snapshots, got {}",
            lines.len()
        );
        for line in lines {
            assert!(line.starts_with("{\"schema_version\":1,"));
            assert!(line.contains("\"runtime_id\":"));
            assert!(line.ends_with('}'));
        }

        std::fs::remove_file(&path).expect("remove log");
        runtime.shutdown_background();
    }

    #[test]
    fn zero_interval_is_clamped_and_finishes_cleanly() {
        let path = temp_log_path("zero-interval");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let runtime = two_worker_runtime();
        let started = Instant::now();
        let guard = recorder.spawn_sampler(runtime.handle().clone(), Duration::ZERO);
        std::thread::sleep(Duration::from_millis(20));
        guard.finish().expect("finish");
        let elapsed = started.elapsed();

        let contents = std::fs::read_to_string(&path).expect("read log");
        let lines = contents.lines().count();
        assert!(
            lines >= 2,
            "expected initial and final snapshots, got {lines}"
        );
        // Each sampled line needs at least the clamped 1ms wait, so a busy
        // loop at Duration::ZERO would produce orders of magnitude more lines.
        let max_lines = usize::try_from(elapsed.as_millis()).expect("elapsed fits usize") + 100;
        assert!(
            lines <= max_lines,
            "zero interval should clamp to 1ms, got {lines} lines in {elapsed:?}"
        );

        std::fs::remove_file(&path).expect("remove log");
        runtime.shutdown_background();
    }

    #[test]
    fn finish_propagates_poisoned_writer_lock() {
        let path = temp_log_path("poisoned");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let sampler = Arc::clone(&recorder.sampler);
        let _ = std::thread::spawn(move || {
            let _guard = sampler.writer.lock().expect("lock writer");
            panic!("poison the writer lock");
        })
        .join();

        let runtime = two_worker_runtime();
        let guard = recorder.spawn_sampler(runtime.handle().clone(), Duration::from_millis(1));
        let error = guard.finish().expect_err("poisoned writer must surface");
        assert!(
            error.to_string().contains("poisoned"),
            "unexpected error: {error}"
        );

        std::fs::remove_file(&path).expect("remove log");
        runtime.shutdown_background();
    }

    #[test]
    fn finish_propagates_write_error() {
        let path = temp_log_path("write-error");
        std::fs::write(&path, b"").expect("create log");
        let file = std::fs::File::open(&path).expect("open read-only");
        let recorder = RuntimeMetricsRecorder {
            path: path.clone(),
            sampler: Arc::new(SharedSampler::new(BufWriter::new(file))),
        };

        let runtime = two_worker_runtime();
        let guard = recorder.spawn_sampler(runtime.handle().clone(), Duration::from_millis(1));
        let error = guard
            .finish()
            .expect_err("read-only log must surface a write error");
        assert!(error.raw_os_error().is_some(), "unexpected error: {error}");

        std::fs::remove_file(&path).expect("remove log");
        runtime.shutdown_background();
    }

    fn wait_for_runtime_lines(path: &std::path::Path, required: &[(&str, usize)]) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let contents = std::fs::read_to_string(path).expect("read log");
            let ready = required.iter().all(|(label, min_lines)| {
                let needle = format!("\"runtime_name\":\"{label}\"");
                contents
                    .lines()
                    .filter(|line| line.contains(&needle))
                    .count()
                    >= *min_lines
            });
            if ready {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn recorder_samples_multiple_sharded_and_multithread_runtimes() {
        let path = temp_log_path("multi-runtimes");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let control = current_thread_runtime();
        let worker_0 = current_thread_runtime();
        let worker_1 = current_thread_runtime();
        let disk_io = two_worker_runtime();

        let manual = recorder
            .record_named_snapshot(control.handle(), "control")
            .expect("manual named snapshot");
        assert_eq!(manual.runtime_name.as_deref(), Some("control"));
        assert_eq!(
            manual.runtime_id.as_deref(),
            Some(control.handle().id().to_string().as_str())
        );

        let guard_control = recorder.spawn_named_sampler(
            control.handle().clone(),
            "control",
            Duration::from_millis(2),
        );
        let guard_w0 = recorder.spawn_named_sampler(
            worker_0.handle().clone(),
            "worker-0",
            Duration::from_millis(2),
        );
        let guard_w1 = recorder.spawn_named_sampler(
            worker_1.handle().clone(),
            "worker-1",
            Duration::from_millis(2),
        );
        let guard_io = recorder.spawn_named_sampler(
            disk_io.handle().clone(),
            "disk-io",
            Duration::from_millis(5),
        );

        // Wait until every runtime emits at least one periodic sample
        // (control also has one manual snapshot).
        wait_for_runtime_lines(
            &path,
            &[
                ("control", 3),
                ("worker-0", 2),
                ("worker-1", 2),
                ("disk-io", 2),
            ],
        );

        // Unregister one runtime early and confirm the others keep sampling.
        guard_w0.finish().expect("finish worker-0");
        let w1_before = std::fs::read_to_string(&path)
            .expect("read log")
            .lines()
            .filter(|line| line.contains("\"runtime_name\":\"worker-1\""))
            .count();
        wait_for_runtime_lines(&path, &[("worker-1", w1_before + 1)]);
        guard_control.finish().expect("finish control");
        guard_w1.finish().expect("finish worker-1");
        guard_io.finish().expect("finish disk-io");

        let contents = std::fs::read_to_string(&path).expect("read log");
        for (label, expected_workers, min_lines) in [
            ("control", 1, 4_usize),
            ("worker-0", 1, 3_usize),
            ("worker-1", 1, 3_usize),
            ("disk-io", 2, 3_usize),
        ] {
            let needle = format!("\"runtime_name\":\"{label}\"");
            let count = contents
                .lines()
                .filter(|line| line.contains(&needle))
                .count();
            assert!(
                count >= min_lines,
                "expected at least {min_lines} snapshots (including periodic) for {label}, got {count}\n{contents}"
            );
            let workers_needle = format!("\"num_workers\":{expected_workers}");
            assert!(
                contents
                    .lines()
                    .any(|line| line.contains(&needle) && line.contains(&workers_needle)),
                "expected {label} to report {expected_workers} workers"
            );
        }

        // Confirm the shared sampler thread can be restarted after all guards exit.
        let restarted = recorder.spawn_named_sampler(
            control.handle().clone(),
            "restarted",
            Duration::from_millis(2),
        );
        restarted.finish().expect("finish restarted");
        let after = std::fs::read_to_string(&path).expect("read log after restart");
        assert!(
            after
                .lines()
                .filter(|l| l.contains("\"runtime_name\":\"restarted\""))
                .count()
                >= 2
        );

        std::fs::remove_file(&path).expect("remove log");
        control.shutdown_background();
        worker_0.shutdown_background();
        worker_1.shutdown_background();
        disk_io.shutdown_background();
    }

    #[test]
    fn oversized_interval_returns_error_instead_of_panicking() {
        let path = temp_log_path("oversized-interval");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let runtime = current_thread_runtime();

        let guard = recorder.spawn_sampler(runtime.handle().clone(), Duration::MAX);
        let err = guard
            .finish()
            .expect_err("Duration::MAX should return InvalidInput");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        std::fs::remove_file(&path).expect("remove log");
        runtime.shutdown_background();
    }

    #[test]
    fn retiring_sampler_exits_even_if_new_runtime_registers_immediately() {
        let path = temp_log_path("retire-generation");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let rt_a = current_thread_runtime();
        let rt_b = current_thread_runtime();

        let mut guard_a =
            recorder.spawn_named_sampler(rt_a.handle().clone(), "first", Duration::from_secs(60));
        let token_a = guard_a.token.take().expect("first token");
        let retiring_thread = recorder
            .sampler
            .unregister(token_a)
            .expect("first sampler thread");

        // Register B before joining A's retiring thread: B starts a new generation,
        // and A's old thread must exit immediately without waiting for B.
        let guard_b =
            recorder.spawn_named_sampler(rt_b.handle().clone(), "second", Duration::from_millis(2));
        retiring_thread
            .join()
            .expect("old sampler thread exits cleanly");
        guard_a.finished = true;

        wait_for_runtime_lines(&path, &[("second", 2)]);

        guard_b.finish().expect("finish second");
        let contents = std::fs::read_to_string(&path).expect("read log");
        assert!(
            contents
                .lines()
                .filter(|line| line.contains("\"runtime_name\":\"second\""))
                .count()
                >= 3,
            "expected replacement sampler to record periodic snapshots:\n{contents}"
        );

        std::fs::remove_file(&path).expect("remove log");
        rt_a.shutdown_background();
        rt_b.shutdown_background();
    }

    #[test]
    fn from_env_is_none_when_variable_is_unset() {
        if std::env::var_os(super::super::RUNTIME_METRICS_LOG_ENV).is_some() {
            return;
        }
        let recorder = RuntimeMetricsRecorder::from_env().expect("from_env");
        assert!(recorder.is_none());
    }
}
