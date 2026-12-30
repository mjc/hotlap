//! Record labeled Rayon jobs and pool metrics for Hot Lap on stable Rust.
//!
//! Register each pool once. Only jobs submitted or wrapped through the
//! registration contribute intervals and utilization.
//!
//! ```
//! use hotlap_rayon::RayonRecorder;
//! use rayon::prelude::*;
//!
//! let recorder = RayonRecorder::from_env()?;
//! let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
//! let jobs = recorder.pool(&pool, "compute");
//! let sum = pool.install(|| (0..100).into_par_iter()
//!     .map(jobs.map("square", |x: i32| x * x)).sum::<i32>());
//! assert_eq!(sum, 328350);
//! jobs.finish()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
#![forbid(unsafe_code)]

mod events;
mod iterator;
pub use iterator::ProfiledIterator;
mod pool;
pub use pool::{OwnedProfiledPool, PoolBuilder};
mod worker_time;
pub use events::{EventLog, RAYON_LOG_ENV};
use hotlap_tokio::JobLabel;
use rayon::ThreadPool;
use std::{
    io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

#[cfg(feature = "tracing")]
pub use hotlap_tokio::{HotlapTracingLayer, layer, layer_from_env};
pub use hotlap_tokio::{
    RUNTIME_METRICS_LOG_ENV, STITCH_LOG_ENV, STITCH_MODE_ENV, TaskStitchRecorder,
};

#[cfg(feature = "runtime-metrics")]
mod metrics;
#[cfg(feature = "runtime-metrics")]
pub use hotlap_tokio::{
    RuntimeMetricsGuard, RuntimeMetricsRecorder, RuntimeMetricsSnapshot, WorkerMetricsSnapshot,
};
use std::time::{Duration, Instant};

/// Shared recording outputs. Create one per process and reuse it for all pools.
#[derive(Default)]
pub struct RayonRecorder {
    events: Option<Arc<EventLog>>,
    stitch: Option<Arc<TaskStitchRecorder>>,
    #[cfg(feature = "runtime-metrics")]
    metrics: Option<Arc<RuntimeMetricsRecorder>>,
    #[cfg(feature = "runtime-metrics")]
    interval: Option<Duration>,
}

impl RayonRecorder {
    /// Uses the Hot Lap environment, returning a pass-through recorder when unset.
    ///
    /// # Errors
    /// Returns an error if a configured output cannot be opened.
    pub fn from_env() -> io::Result<Self> {
        Ok(Self {
            events: EventLog::from_env()?.map(Arc::new),
            stitch: TaskStitchRecorder::from_env()?.map(Arc::new),
            #[cfg(feature = "runtime-metrics")]
            metrics: RuntimeMetricsRecorder::from_env()?.map(Arc::new),
            #[cfg(feature = "runtime-metrics")]
            interval: None,
        })
    }

    /// Writes job, partition and worker observations to a shared event log.
    #[must_use]
    pub fn with_events(mut self, events: Arc<EventLog>) -> Self {
        self.events = Some(events);
        self
    }

    /// Reuses a stitch writer, including its summary and lifecycle configuration.
    #[must_use]
    pub fn with_stitch(mut self, recorder: Arc<TaskStitchRecorder>) -> Self {
        self.stitch = Some(recorder);
        self
    }

    /// Enables pool snapshots on the recorder's shared sampler thread.
    #[cfg(feature = "runtime-metrics")]
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<RuntimeMetricsRecorder>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Sets the sampling period. Defaults to 100 ms with a minimum of 1 ms.
    #[cfg(feature = "runtime-metrics")]
    #[must_use]
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = Some(interval);
        self
    }

    /// Starts one named pool registration. Identical names still get distinct IDs.
    #[must_use]
    pub fn pool<'a>(&self, pool: &'a ThreadPool, name: &str) -> ProfiledPool<&'a ThreadPool> {
        ProfiledPool {
            pool,
            contains_worker: |p| p.current_thread_index().is_some(),
            session: self.register(name, pool.current_num_threads()),
        }
    }

    /// Registers the current Rayon pool for iterator and scoped callbacks.
    /// Call once outside a worker to use the global pool. Registration
    /// broadcasts to all workers, so do it before starting blocking work.
    #[must_use]
    pub fn current_pool(&self, name: &str) -> ProfiledPool<impl Send + Sync> {
        let mut threads = if self.enabled() {
            rayon::broadcast(|ctx| (ctx.index(), std::thread::current().id()))
        } else {
            Vec::new()
        };
        threads.sort_unstable_by_key(|&(index, _)| index);
        ProfiledPool {
            session: self.register(name, threads.len()),
            pool: threads,
            contains_worker: |threads| {
                rayon::current_thread_index()
                    .and_then(|i| threads.get(i))
                    .is_some_and(|(_, id)| *id == std::thread::current().id())
            },
        }
    }

    /// Whether at least one recording output is configured.
    #[must_use]
    pub fn enabled(&self) -> bool {
        #[cfg(feature = "runtime-metrics")]
        if self.metrics.is_some() {
            return true;
        }
        self.stitch.is_some() || self.events.is_some()
    }

    fn register(&self, name: &str, workers: usize) -> Arc<Session> {
        static NEXT_POOL: AtomicU64 = AtomicU64::new(1);
        let pool_id = format!("rayon:{}", NEXT_POOL.fetch_add(1, Relaxed));
        #[cfg(feature = "runtime-metrics")]
        let counters = self
            .metrics
            .as_ref()
            .map(|_| Arc::new(metrics::Counters::new(&pool_id, name, workers)));
        #[cfg(feature = "runtime-metrics")]
        let sampler = self
            .metrics
            .as_ref()
            .zip(counters.as_ref())
            .map(|(writer, state)| {
                let source = Arc::clone(state);
                writer.sample_with(
                    self.interval.unwrap_or(Duration::from_millis(100)),
                    move || source.snapshot(),
                )
            });
        let session = Arc::new(Session {
            pool_id,
            events: self.events.clone(),
            enabled: self.enabled(),
            stitch: self.stitch.clone(),
            #[cfg(feature = "runtime-metrics")]
            counters,
            #[cfg(feature = "runtime-metrics")]
            sampler,
        });
        if session.events.is_some() {
            session.event(serde_json::json!({
                "kind": "pool",
                "name": name,
                "workers": workers,
                "available_parallelism": std::thread::available_parallelism().ok(),
            }));
        }
        session
    }
}

struct Session {
    pool_id: String,
    events: Option<Arc<EventLog>>,
    enabled: bool,
    stitch: Option<Arc<TaskStitchRecorder>>,
    #[cfg(feature = "runtime-metrics")]
    counters: Option<Arc<metrics::Counters>>,
    #[cfg(feature = "runtime-metrics")]
    sampler: Option<RuntimeMetricsGuard>,
}

/// An existing Rayon pool with opt-in instrumentation. Dropping it leaves the pool running.
pub struct ProfiledPool<P> {
    pool: P,
    contains_worker: fn(&P) -> bool,
    session: Arc<Session>,
}

impl<P: std::borrow::Borrow<ThreadPool>> ProfiledPool<P> {
    fn submit(&self, name: &str, always_enqueue: bool) -> Job {
        let external = self.pool.borrow().current_thread_index().is_none();
        Job::new(
            &self.session,
            name,
            self.label(name),
            external,
            always_enqueue || external,
        )
    }

    /// Runs a labeled closure synchronously on this pool.
    pub fn install<R: Send>(&self, label: &str, work: impl FnOnce() -> R + Send) -> R {
        let job = self.submit(label, false);
        self.pool.borrow().install(move || job.run(work))
    }

    /// Queues a detached job. Rayon retains its usual panic and scheduling policies.
    pub fn spawn(&self, label: &str, work: impl FnOnce() + Send + 'static) {
        let job = self.submit(label, true);
        self.pool.borrow().spawn(move || job.run(work));
    }

    /// Queues a detached job using Rayon's FIFO scheduling preference.
    pub fn spawn_fifo(&self, label: &str, work: impl FnOnce() + Send + 'static) {
        let job = self.submit(label, true);
        self.pool.borrow().spawn_fifo(move || job.run(work));
    }
}

impl<P> ProfiledPool<P> {
    fn label(&self, name: &str) -> Option<JobLabel> {
        self.session.stitch.as_ref()?.rayon_job_label(name)
    }

    /// Labels a closure for `pool.join`, `scope.spawn`, or other scoped work.
    /// Run the closure on this registration's pool. Other pools are ignored.
    pub fn instrument<R, F: FnOnce() -> R>(
        &self,
        label: &str,
        work: F,
    ) -> impl FnOnce() -> R + use<'_, R, F, P> {
        let job_label = self.label(label);
        let name = self.session.events.as_ref().map(|_| label.to_owned());
        move || {
            if self.session.enabled && (self.contains_worker)(&self.pool) {
                Job::new(
                    &self.session,
                    name.as_deref().unwrap_or_default(),
                    job_label,
                    false,
                    false,
                )
                .run(work)
            } else {
                work()
            }
        }
    }

    /// Wraps a parallel iterator callback. The label is interned once. Execute
    /// the iterator on the registered pool.
    pub fn map<'a, T, R, F: Fn(T) -> R + 'a>(
        &'a self,
        label: &str,
        work: F,
    ) -> impl Fn(T) -> R + 'a {
        let label = self.label(label);
        move |item| {
            if !self.session.enabled || !(self.contains_worker)(&self.pool) {
                return work(item);
            }
            // An iterator item is not a separately submitted Rayon job.
            // Group its intervals under the label to bound summary memory.
            #[cfg(feature = "runtime-metrics")]
            let _item = self.session.counters.as_ref().map(|c| c.item());
            self.session.execute(label.as_ref(), 0, || work(item))
        }
    }

    /// Reads counters without writing to the sampler log.
    #[cfg(feature = "runtime-metrics")]
    #[must_use]
    pub fn snapshot(&self) -> Option<RuntimeMetricsSnapshot> {
        self.session.counters.as_ref().map(|s| s.snapshot())
    }

    /// Records the last pool snapshot and flushes both outputs.
    ///
    /// # Errors
    /// Reports outstanding jobs or the first sampling or write failure.
    /// Detached jobs retain the recording until they finish.
    pub fn finish(self) -> io::Result<()> {
        Session::finish(self.session)
    }
}

impl Session {
    fn finish(self: Arc<Self>) -> io::Result<()> {
        let session = Arc::try_unwrap(self).map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "Rayon jobs are still outstanding",
            )
        })?;
        #[cfg(feature = "runtime-metrics")]
        let result = session.sampler.map_or(Ok(()), RuntimeMetricsGuard::finish);
        #[cfg(not(feature = "runtime-metrics"))]
        let result = Ok(());
        result
            .and(session.stitch.as_ref().map_or(Ok(()), |s| s.flush()))
            .and(session.events.as_ref().map_or(Ok(()), |s| s.flush()))
    }
}

pub(crate) fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn mono_ns_now() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    duration_ns(ORIGIN.get_or_init(Instant::now).elapsed())
}

struct Job {
    session: Arc<Session>,
    label: Option<JobLabel>,
    id: u64,
    #[cfg(feature = "runtime-metrics")]
    queued: std::cell::Cell<bool>,
    timing: Option<JobTiming>,
}

struct JobTiming {
    label: String,
    external: bool,
    submit_ns: Option<u64>,
    start_ns: Option<u64>,
    end_ns: Option<u64>,
}

impl Job {
    fn new(
        session: &Arc<Session>,
        name: &str,
        label: Option<JobLabel>,
        external: bool,
        enqueued: bool,
    ) -> Self {
        static NEXT_JOB: AtomicU64 = AtomicU64::new(1 << 31);
        let id = if session.enabled {
            let id = NEXT_JOB.fetch_add(1, Relaxed);
            if let Some(label) = &label {
                label.submit(id);
            }
            id
        } else {
            0
        };
        #[cfg(feature = "runtime-metrics")]
        if let Some(counters) = &session.counters {
            counters.alive.fetch_add(1, Relaxed);
            if external {
                counters.queued.fetch_add(1, Relaxed);
            }
        }
        let timing = session.events.is_some().then(|| JobTiming {
            label: name.to_owned(),
            external,
            submit_ns: enqueued.then(mono_ns_now),
            start_ns: None,
            end_ns: None,
        });
        Self {
            session: Arc::clone(session),
            label,
            id,
            #[cfg(feature = "runtime-metrics")]
            queued: std::cell::Cell::new(external),
            timing,
        }
    }

    #[cfg(feature = "runtime-metrics")]
    fn dequeue(&self) {
        if self.queued.replace(false)
            && let Some(counters) = &self.session.counters
        {
            counters.queued.fetch_sub(1, Relaxed);
        }
    }

    fn run<R>(mut self, work: impl FnOnce() -> R) -> R {
        #[cfg(feature = "runtime-metrics")]
        self.dequeue();
        if let Some(timing) = &mut self.timing {
            timing.start_ns = Some(mono_ns_now());
        }
        let _sample = self.session.observe_job();
        let result = self.session.execute(self.label.as_ref(), self.id, work);
        if let Some(timing) = &mut self.timing {
            timing.end_ns = Some(mono_ns_now());
        }
        result
    }
}

impl Session {
    fn execute<R>(&self, label: Option<&JobLabel>, id: u64, work: impl FnOnce() -> R) -> R {
        #[cfg(feature = "runtime-metrics")]
        let _busy = self
            .counters
            .as_ref()
            .map(|c| c.enter(rayon::current_thread_index().expect("job runs on a Rayon worker")));
        if !self.enabled {
            return work();
        }
        match label {
            Some(label) => label.run(id, work),
            None => work(),
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        #[cfg(feature = "runtime-metrics")]
        self.dequeue();
        if let Some(timing) = &self.timing {
            let (status, end_ns, queue_ns, duration_ns) = match (timing.start_ns, timing.end_ns) {
                (None, _) => ("cancelled", mono_ns_now(), None, None),
                (Some(start), end) => {
                    let (status, end) = match end {
                        Some(end) => ("completed", end),
                        None => ("panicked", mono_ns_now()),
                    };
                    (
                        status,
                        end,
                        timing.submit_ns.map(|submit| start.saturating_sub(submit)),
                        Some(end.saturating_sub(start)),
                    )
                }
            };
            let mut event = serde_json::json!({
                "kind": "job",
                "label": timing.label,
                "job_id": self.id,
                "status": status,
                "external": timing.external,
                "end_ns": end_ns,
            });
            if let Some(submit_ns) = timing.submit_ns {
                event["submit_ns"] = serde_json::json!(submit_ns);
            }
            if let Some(start_ns) = timing.start_ns {
                event["start_ns"] = serde_json::json!(start_ns);
            }
            if let Some(queue_ns) = queue_ns {
                event["queue_ns"] = serde_json::json!(queue_ns);
            }
            if let Some(duration_ns) = duration_ns {
                event["duration_ns"] = serde_json::json!(duration_ns);
            }
            self.session.event(event);
        }
        if let Some(label) = &self.label {
            label.terminate(self.id);
        }
        #[cfg(feature = "runtime-metrics")]
        if let Some(counters) = &self.session.counters {
            counters.alive.fetch_sub(1, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_job_emits_cancelled_without_queue_or_duration() {
        let dir = tempfile::tempdir().unwrap();
        let events_path = dir.path().join("cancelled.jsonl");
        let recorder = RayonRecorder::default()
            .with_events(Arc::new(EventLog::to_path(&events_path).unwrap()));
        let session = recorder.register("cancel", 1);

        let ext = Job::new(&session, "cancelled_ext", None, true, true);
        let int = Job::new(&session, "cancelled_int", None, false, false);
        drop(ext);
        drop(int);

        #[cfg(feature = "runtime-metrics")]
        if let Some(counters) = &session.counters {
            let snap = counters.snapshot();
            assert_eq!(snap.num_alive_tasks, 0);
            assert_eq!(snap.global_queue_depth, 0);
        }

        Session::finish(session).unwrap();
        let jobs: Vec<serde_json::Value> = std::fs::read_to_string(&events_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|event: &serde_json::Value| event["kind"] == "job")
            .collect();
        assert_eq!(jobs.len(), 2);
        assert_ne!(jobs[0]["job_id"], jobs[1]["job_id"]);
        for (event, expected_label, expected_external, has_submit) in [
            (&jobs[0], "cancelled_ext", true, true),
            (&jobs[1], "cancelled_int", false, false),
        ] {
            assert_eq!(event["label"], expected_label);
            assert_eq!(event["external"], expected_external);
            assert_eq!(event["status"], "cancelled");
            assert!(event["job_id"].as_u64().unwrap() >= 1 << 31);
            assert!(event["tid"].as_u64().is_some());
            assert!(event["end_ns"].as_u64().is_some());
            assert_eq!(event.get("submit_ns").is_some(), has_submit);
            if let Some(submit_ns) = event.get("submit_ns").and_then(serde_json::Value::as_u64) {
                assert!(event["end_ns"].as_u64().unwrap() >= submit_ns);
            }
            assert!(event.get("start_ns").is_none());
            assert!(event.get("queue_ns").is_none());
            assert!(event.get("duration_ns").is_none());
        }
    }
}
