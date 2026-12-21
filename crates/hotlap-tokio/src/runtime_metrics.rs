//! Stable Tokio runtime metrics sampling into a JSONL file.
//!
//! Every line is one [`RuntimeMetricsSnapshot`] encoded as
//! `{"schema_version":1,"unix_ns":...,"num_workers":...,"num_alive_tasks":...,
//! "global_queue_depth":...,"workers":[...]}`. Only stable
//! `tokio::runtime::RuntimeMetrics` accessors are used, so no
//! `--cfg tokio_unstable` build is required.
//!
//! Set `HOTLAP_RUNTIME_METRICS_LOG` to a file path and call
//! [`RuntimeMetricsRecorder::from_env`] to enable a sampler.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::runtime::{Handle, Id, RuntimeMetrics};

const SAMPLER_THREAD_NAME: &str = "hotlap-rt-metrics";
const LOCK_POISONED: &str = "runtime metrics writer lock poisoned";
const MIN_SAMPLER_INTERVAL: Duration = Duration::from_millis(1);
const SAMPLER_THREAD_PANICKED: &str = "runtime metrics sampler thread panicked";

/// Per-worker counters sampled from [`RuntimeMetrics`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerMetricsSnapshot {
    /// Worker index, stable for the lifetime of the runtime.
    pub worker: usize,
    /// Total time the worker spent busy, or `None` when the target cannot
    /// provide 64-bit atomics.
    pub total_busy_ns: Option<u64>,
    /// Times the worker parked, or `None` without 64-bit atomics.
    pub park_count: Option<u64>,
    /// Times the worker parked and unparked, or `None` without 64-bit atomics.
    pub park_unpark_count: Option<u64>,
}

impl WorkerMetricsSnapshot {
    #[cfg(target_has_atomic = "64")]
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

/// One point-in-time sample of a Tokio runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeMetricsSnapshot {
    /// Wall-clock timestamp in nanoseconds since the Unix epoch.
    pub unix_ns: u128,
    /// Number of worker threads in the runtime.
    pub num_workers: usize,
    /// Tasks currently alive on the runtime.
    pub num_alive_tasks: usize,
    /// Tasks waiting in the global scheduler queue.
    pub global_queue_depth: usize,
    /// Per-worker counters, ordered by worker index.
    pub workers: Vec<WorkerMetricsSnapshot>,
}

impl RuntimeMetricsSnapshot {
    /// Encodes the snapshot as one JSONL line without a trailing newline.
    #[must_use]
    pub fn to_json_line(&self) -> String {
        let mut line = String::with_capacity(128 + self.workers.len() * 96);
        line.push_str("{\"schema_version\":1,\"unix_ns\":");
        line.push_str(&self.unix_ns.to_string());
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

/// Appends runtime metric snapshots to a JSONL file.
pub struct RuntimeMetricsRecorder {
    path: PathBuf,
    writer: Arc<Mutex<BufWriter<File>>>,
    bound_runtime_id: Arc<Mutex<Option<Id>>>,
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
            writer: Arc::new(Mutex::new(BufWriter::new(file))),
            bound_runtime_id: Arc::new(Mutex::new(None)),
        })
    }

    /// Returns the log file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Samples the runtime behind `handle` without writing it anywhere.
    #[must_use]
    pub fn capture_snapshot(handle: &Handle) -> RuntimeMetricsSnapshot {
        let metrics = handle.metrics();
        let num_workers = metrics.num_workers();
        let mut workers = Vec::with_capacity(num_workers);
        for worker in 0..num_workers {
            workers.push(WorkerMetricsSnapshot::capture(&metrics, worker));
        }
        RuntimeMetricsSnapshot {
            unix_ns: unix_nanos(),
            num_workers,
            num_alive_tasks: metrics.num_alive_tasks(),
            global_queue_depth: metrics.global_queue_depth(),
            workers,
        }
    }

    /// Samples the runtime and appends the snapshot as one JSONL line.
    ///
    /// # Errors
    ///
    /// Returns an error when the log file cannot be written or flushed.
    pub fn record_snapshot(&self, handle: &Handle) -> io::Result<RuntimeMetricsSnapshot> {
        ensure_runtime_id(&self.bound_runtime_id, handle.id())?;
        record_snapshot_to(handle, &self.writer)
    }

    /// Records an initial snapshot, then samples every `interval` from a
    /// dedicated OS thread until the returned guard is finished or dropped.
    ///
    /// The sampling thread sleeps on a channel receive instead of occupying a
    /// Tokio worker. `interval` is clamped to at least one millisecond, so
    /// `Duration::ZERO` becomes `1ms` and the sampler thread never busy-loops
    /// at 100% CPU.
    ///
    /// The first error from the initial snapshot write, the sampler thread's
    /// writes, thread spawn, or thread join is retained and returned by
    /// [`RuntimeMetricsGuard::finish`]. A recorder is bound to the first
    /// runtime ID it observes; passing a handle from a different runtime
    /// returns a finished guard without spawning a sampler or writing snapshots,
    /// and [`RuntimeMetricsGuard::finish`] surfaces `io::ErrorKind::InvalidInput`.
    /// Call `finish()` explicitly so binding or write errors are never missed
    /// on `Drop`. If the thread cannot be spawned, the guard still records a
    /// final snapshot when it finishes.
    #[must_use]
    pub fn spawn_sampler(&self, handle: Handle, interval: Duration) -> RuntimeMetricsGuard {
        let interval = interval.max(MIN_SAMPLER_INTERVAL);
        let first_error = Arc::new(Mutex::new(None));
        if let Err(err) = ensure_runtime_id(&self.bound_runtime_id, handle.id()) {
            record_first_error(&first_error, &err);
            return RuntimeMetricsGuard {
                handle,
                writer: Arc::clone(&self.writer),
                first_error,
                stop: None,
                thread: None,
                finished: true,
            };
        }
        if let Err(err) = record_snapshot_to(&handle, &self.writer) {
            record_first_error(&first_error, &err);
        }
        let (stop, stop_rx) = mpsc::channel();
        let writer = Arc::clone(&self.writer);
        let sampler_handle = handle.clone();
        let sampler_error = Arc::clone(&first_error);
        let thread = match thread::Builder::new()
            .name(SAMPLER_THREAD_NAME.to_owned())
            .spawn(move || {
                run_sampler(&sampler_handle, &writer, &stop_rx, interval, &sampler_error);
            }) {
            Ok(thread) => Some(thread),
            Err(err) => {
                record_first_error(&first_error, &err);
                None
            }
        };
        RuntimeMetricsGuard {
            handle,
            writer: Arc::clone(&self.writer),
            first_error,
            stop: Some(stop),
            thread,
            finished: false,
        }
    }

    /// Flushes buffered JSONL lines to disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the buffered writer cannot be flushed.
    pub fn flush(&self) -> io::Result<()> {
        flush_writer(&self.writer)
    }
}

/// Keeps a background runtime metrics sampler alive.
pub struct RuntimeMetricsGuard {
    handle: Handle,
    writer: Arc<Mutex<BufWriter<File>>>,
    first_error: Arc<Mutex<Option<io::Error>>>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    finished: bool,
}

impl RuntimeMetricsGuard {
    /// Stops sampling, joins the sampler thread, records a final snapshot, and
    /// flushes the log.
    ///
    /// # Errors
    ///
    /// Returns the first error recorded by the sampler thread, the initial
    /// snapshot write, thread spawn, thread join, the final snapshot write, or
    /// the final flush.
    pub fn finish(mut self) -> io::Result<()> {
        let already_finished = self.finished;
        self.finished = true;
        if !already_finished {
            self.stop_and_join();
            if let Err(err) = record_snapshot_to(&self.handle, &self.writer) {
                record_first_error(&self.first_error, &err);
            }
            if let Err(err) = flush_writer(&self.writer) {
                record_first_error(&self.first_error, &err);
            }
        }
        take_first_error(&self.first_error)
    }

    fn stop_and_join(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take()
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
        self.stop_and_join();
        let _ = record_snapshot_to(&self.handle, &self.writer);
        let _ = flush_writer(&self.writer);
    }
}

fn ensure_runtime_id(bound: &Mutex<Option<Id>>, runtime_id: Id) -> io::Result<()> {
    let mut guard = bound
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = *guard
        && existing != runtime_id
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "runtime metrics recorder is already bound to runtime {existing}, cannot record runtime {runtime_id}"
            ),
        ));
    }
    *guard = Some(runtime_id);
    Ok(())
}

fn run_sampler(
    handle: &Handle,
    writer: &Mutex<BufWriter<File>>,
    stop: &mpsc::Receiver<()>,
    interval: Duration,
    first_error: &Mutex<Option<io::Error>>,
) {
    while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(interval) {
        if let Err(err) = record_snapshot_to(handle, writer) {
            record_first_error(first_error, &err);
        }
    }
}

fn record_snapshot_to(
    handle: &Handle,
    writer: &Mutex<BufWriter<File>>,
) -> io::Result<RuntimeMetricsSnapshot> {
    let snapshot = RuntimeMetricsRecorder::capture_snapshot(handle);
    let mut writer = writer_lock(writer)?;
    writer.write_all(snapshot.to_json_line().as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(snapshot)
}

fn flush_writer(writer: &Mutex<BufWriter<File>>) -> io::Result<()> {
    writer_lock(writer)?.flush()
}

fn writer_lock(writer: &Mutex<BufWriter<File>>) -> io::Result<MutexGuard<'_, BufWriter<File>>> {
    writer.lock().map_err(|_| io::Error::other(LOCK_POISONED))
}

fn record_first_error(slot: &Mutex<Option<io::Error>>, err: &io::Error) {
    let mut slot = match slot.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    if slot.is_none() {
        *slot = Some(err.raw_os_error().map_or_else(
            || io::Error::new(err.kind(), err.to_string()),
            io::Error::from_raw_os_error,
        ));
    }
}

fn take_first_error(slot: &Mutex<Option<io::Error>>) -> io::Result<()> {
    let mut slot = match slot.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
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

fn unix_nanos() -> u128 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos(),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RuntimeMetricsRecorder, RuntimeMetricsSnapshot, WorkerMetricsSnapshot, unix_nanos,
    };
    use std::io::BufWriter;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn two_worker_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .expect("multi-thread runtime")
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
    fn json_line_writes_null_for_unavailable_worker_counters() {
        let snapshot = RuntimeMetricsSnapshot {
            unix_ns: 0,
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
        let writer = Arc::clone(&recorder.writer);
        let _ = std::thread::spawn(move || {
            let _guard = writer.lock().expect("lock writer");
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
            writer: Arc::new(Mutex::new(BufWriter::new(file))),
            bound_runtime_id: Arc::new(Mutex::new(None)),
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

    #[test]
    fn recorder_rejects_second_runtime() {
        let path = temp_log_path("two-runtimes");
        let recorder = RuntimeMetricsRecorder::to_path(&path).expect("recorder");
        let first = two_worker_runtime();
        let second = two_worker_runtime();

        recorder
            .record_snapshot(first.handle())
            .expect("first runtime should succeed");
        let err = recorder
            .record_snapshot(second.handle())
            .expect_err("second runtime must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let guard = recorder.spawn_sampler(second.handle().clone(), Duration::from_millis(1));
        let sampler_err = guard
            .finish()
            .expect_err("sampler on second runtime must be rejected");
        assert_eq!(sampler_err.kind(), std::io::ErrorKind::InvalidInput);

        std::fs::remove_file(&path).expect("remove log");
        first.shutdown_background();
        second.shutdown_background();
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
