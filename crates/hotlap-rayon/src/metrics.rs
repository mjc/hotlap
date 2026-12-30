use crate::{RuntimeMetricsSnapshot, WorkerMetricsSnapshot};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_POOL: AtomicUsize = AtomicUsize::new(1);

pub(crate) struct Counters {
    id: String,
    name: Option<String>,
    pub(crate) alive: AtomicUsize,
    pub(crate) queued: AtomicUsize,
    workers: Vec<Mutex<Worker>>,
}

// A worker can run a child (or steal a sibling) while its parent is
// suspended. Count the union of intervals, including an in-flight job.
#[derive(Default)]
struct Worker {
    depth: usize,
    started: Option<Instant>,
    elapsed: Duration,
}

impl Worker {
    fn busy(&self) -> Duration {
        self.elapsed + self.started.map_or(Duration::ZERO, |t| t.elapsed())
    }
}

impl Counters {
    pub(crate) fn new(name: &str, workers: usize) -> Self {
        Self {
            id: format!("rayon:{}", NEXT_POOL.fetch_add(1, Relaxed)),
            name: (!name.is_empty()).then(|| name.to_owned()),
            alive: AtomicUsize::new(0),
            queued: AtomicUsize::new(0),
            workers: (0..workers).map(|_| Mutex::default()).collect(),
        }
    }

    pub(crate) fn enter(&self, worker: usize) -> Busy<'_> {
        let slot = &self.workers[worker];
        let mut state = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.depth == 0 {
            state.started = Some(Instant::now());
        }
        state.depth += 1;
        Busy(slot)
    }

    pub(crate) fn item(&self) -> Item<'_> {
        self.alive.fetch_add(1, Relaxed);
        Item(&self.alive)
    }

    pub(crate) fn snapshot(&self) -> RuntimeMetricsSnapshot {
        let workers = self
            .workers
            .iter()
            .enumerate()
            .map(|(worker, slot)| {
                let ns = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .busy()
                    .as_nanos();
                WorkerMetricsSnapshot {
                    worker,
                    total_busy_ns: Some(u64::try_from(ns).unwrap_or(u64::MAX)),
                    park_count: None,
                    park_unpark_count: None,
                }
            })
            .collect();
        RuntimeMetricsSnapshot {
            unix_ns: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            runtime_id: Some(self.id.clone()),
            runtime_name: self.name.clone(),
            num_workers: self.workers.len(),
            num_alive_tasks: self.alive.load(Relaxed),
            global_queue_depth: self.queued.load(Relaxed),
            workers,
        }
    }
}

pub(crate) struct Busy<'a>(&'a Mutex<Worker>);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.depth -= 1;
        if state.depth == 0 {
            state.elapsed = state.busy();
            state.started = None;
        }
    }
}

pub(crate) struct Item<'a>(&'a AtomicUsize);

impl Drop for Item<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}
