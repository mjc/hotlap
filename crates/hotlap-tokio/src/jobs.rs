//! Synchronous job segments use the same clock, OS thread rings, labels and
//! summary sketches as future polls. No Tokio runtime is required.
use super::{SharedSink, TLS_HOT, TaskStitchRecorder, record_poll_to_ring};
use std::cell::Cell;
use std::sync::{Arc, atomic::Ordering};

const HSTL_FLAG_RAYON_JOBS: u8 = 1 << 3;

/// A cached label for repeated executions of a Rayon operation.
#[derive(Clone)]
pub struct JobLabel {
    sink: Arc<SharedSink>,
    alive: Arc<()>,
    id: u32,
    lifecycle: bool,
}

impl TaskStitchRecorder {
    /// Registers a Rayon operation. Returns `None` if the label cannot be
    /// recorded. Check `flush` for any underlying write error.
    #[must_use]
    pub fn rayon_job_label(&self, label: &str) -> Option<JobLabel> {
        self.sink
            .provenance_flags
            .fetch_or(HSTL_FLAG_RAYON_JOBS, Ordering::Release);
        Some(JobLabel {
            sink: Arc::clone(&self.sink),
            alive: Arc::clone(&self.alive),
            id: self
                .sink
                .intern_typed_label(label, super::TAG_RAYON_LABEL_DEF)?,
            lifecycle: self.lifecycle_events,
        })
    }
}

thread_local! {
    static ACTIVE: Cell<Option<Segment>> = const { Cell::new(None) };
}

struct Segment {
    label: JobLabel,
    task: u64,
    start: u64,
}

impl Segment {
    fn finish(&self) {
        let sink = &self.label.sink;
        let duration = sink.now_ticks_raw().saturating_sub(self.start);
        TLS_HOT.with(|tls| {
            let mut state = tls.state.borrow_mut();
            let idx = state.ring_idx_for(sink, &self.label.alive);
            record_poll_to_ring(
                &mut state.rings[idx],
                sink,
                sink.elapsed_ticks(self.start),
                duration,
                self.task,
                self.label.id,
            );
        });
    }
}

// A worker can execute other jobs while waiting inside join/scope. Charge
// each segment only to the innermost job, including during panic unwinding.
struct Resume(Option<Segment>);

impl Drop for Resume {
    fn drop(&mut self) {
        if let Some(current) = ACTIVE.take() {
            current.finish();
        }
        if let Some(mut outer) = self.0.take() {
            outer.start = outer.label.sink.now_ticks_raw();
            ACTIVE.set(Some(outer));
        }
    }
}

impl JobLabel {
    /// Records a submission when lifecycle events are enabled.
    pub fn submit(&self, task: u64) {
        if self.lifecycle {
            self.sink.write_spawn(task, || Some(self.id));
        }
    }

    /// Records completion or cancellation when lifecycle events are enabled.
    pub fn terminate(&self, task: u64) {
        if self.lifecycle {
            self.sink.write_terminate(task);
        }
    }

    /// Records the synchronous execution of a job on this OS thread.
    pub fn run<R>(&self, task: u64, work: impl FnOnce() -> R) -> R {
        let resume = Resume(ACTIVE.take());
        if let Some(outer) = &resume.0 {
            outer.finish();
        }
        let task = if self.sink.summary_only.load(Ordering::Acquire) {
            0
        } else {
            task
        };
        ACTIVE.set(Some(Segment {
            label: self.clone(),
            task,
            start: self.sink.now_ticks_raw(),
        }));
        work()
    }
}

/// Returns the current worker's OS thread ID using the HSTL clock domain's thread mapping.
#[must_use]
pub fn worker_tid() -> u64 {
    super::current_os_tid()
}
