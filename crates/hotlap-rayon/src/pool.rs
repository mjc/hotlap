use crate::{Job, ProfiledPool, RayonRecorder, Session};
use rayon::{ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder};
use std::{
    io,
    sync::{Arc, Condvar, Mutex},
    time::Instant,
};

type LifecycleHandler = dyn Fn(usize) + Send + Sync + 'static;

impl RayonRecorder {
    /// Builds an owned Rayon pool with worker start/exit lifecycle events when
    /// recording is enabled.
    ///
    /// # Errors
    /// Returns an error if Rayon cannot initialize the worker pool.
    pub fn build_pool(
        &self,
        name: &str,
        num_threads: usize,
    ) -> Result<OwnedProfiledPool, ThreadPoolBuildError> {
        self.pool_builder(name).num_threads(num_threads).build()
    }

    /// Starts configuring an owned Rayon pool with worker lifecycle events.
    ///
    /// Current-thread mode is intentionally omitted because its main thread
    /// does not run Rayon's worker exit hook.
    #[must_use]
    pub fn pool_builder<'a>(&'a self, name: &'a str) -> PoolBuilder<'a> {
        PoolBuilder {
            recorder: self,
            name,
            builder: ThreadPoolBuilder::new(),
            start_handler: None,
            exit_handler: None,
        }
    }
}

/// Builder for an [`OwnedProfiledPool`] that records worker start and exit events.
pub struct PoolBuilder<'a> {
    recorder: &'a RayonRecorder,
    name: &'a str,
    builder: ThreadPoolBuilder,
    start_handler: Option<Box<LifecycleHandler>>,
    exit_handler: Option<Box<LifecycleHandler>>,
}

impl PoolBuilder<'_> {
    /// Sets the number of worker threads (`0` lets Rayon choose the default).
    #[must_use]
    pub fn num_threads(mut self, num_threads: usize) -> Self {
        self.builder = self.builder.num_threads(num_threads);
        self
    }

    /// Sets the stack size in bytes for each worker thread.
    #[must_use]
    pub fn stack_size(mut self, stack_size: usize) -> Self {
        self.builder = self.builder.stack_size(stack_size);
        self
    }

    /// Sets the naming closure for worker threads.
    #[must_use]
    pub fn thread_name<F>(mut self, closure: F) -> Self
    where
        F: FnMut(usize) -> String + 'static,
    {
        self.builder = self.builder.thread_name(closure);
        self
    }

    /// Runs an additional callback after each worker emits `worker_start`.
    #[must_use]
    pub fn start_handler<H>(mut self, start_handler: H) -> Self
    where
        H: Fn(usize) + Send + Sync + 'static,
    {
        self.start_handler = Some(Box::new(start_handler));
        self
    }

    /// Runs an additional callback after each worker emits `worker_exit`.
    #[must_use]
    pub fn exit_handler<H>(mut self, exit_handler: H) -> Self
    where
        H: Fn(usize) + Send + Sync + 'static,
    {
        self.exit_handler = Some(Box::new(exit_handler));
        self
    }

    /// Builds the worker pool and registers its session.
    ///
    /// # Errors
    /// Returns an error if Rayon cannot initialize the worker pool.
    pub fn build(self) -> Result<OwnedProfiledPool, ThreadPoolBuildError> {
        let PoolBuilder {
            recorder,
            name,
            mut builder,
            start_handler,
            exit_handler,
        } = self;

        if !recorder.enabled() {
            if let Some(handler) = start_handler {
                builder = builder.start_handler(handler);
            }
            if let Some(handler) = exit_handler {
                builder = builder.exit_handler(handler);
            }
            let pool = builder.build()?;
            let session = recorder.register(name, pool.current_num_threads());
            return Ok(OwnedProfiledPool::new(pool, session, None));
        }

        let lifecycle = Arc::new(Lifecycle::default());
        let start_lifecycle = Arc::clone(&lifecycle);
        let exit_lifecycle = Arc::clone(&lifecycle);

        builder = builder.start_handler(move |index| {
            if let Some(session) = start_lifecycle.wait_session() {
                session.event(serde_json::json!({
                    "kind": "worker_start",
                    "worker": index,
                }));
            }
            if let Some(handler) = &start_handler {
                handler(index);
            }
        });

        builder = builder.exit_handler(move |index| {
            let _done = ExitGuard(&exit_lifecycle);
            if let Some(session) = exit_lifecycle.wait_session() {
                session.event(serde_json::json!({
                    "kind": "worker_exit",
                    "worker": index,
                }));
                // Drop `session` before `_done` signals exit so `finish()` can unwrap it.
            }
            if let Some(handler) = &exit_handler {
                handler(index);
            }
        });

        let pool = match builder.build() {
            Ok(pool) => pool,
            Err(err) => {
                lifecycle.abort();
                return Err(err);
            }
        };
        let num_threads = pool.current_num_threads();
        let session = recorder.register(name, num_threads);
        lifecycle.publish(Arc::clone(&session), num_threads);
        Ok(OwnedProfiledPool::new(pool, session, Some(lifecycle)))
    }
}

/// An owned Rayon pool with opt-in job, join, and worker lifecycle recording.
///
/// Calling [`finish`](Self::finish) shuts down the pool and waits for every
/// worker to emit `worker_exit` before flushing the recording. Dropping without
/// `finish` leaves shutdown non-blocking and releases the lifecycle's session
/// reference once the last worker exits.
pub struct OwnedProfiledPool {
    inner: ProfiledPool<ThreadPool>,
    lifecycle: Option<Arc<Lifecycle>>,
}

impl OwnedProfiledPool {
    fn new(pool: ThreadPool, session: Arc<Session>, lifecycle: Option<Arc<Lifecycle>>) -> Self {
        Self {
            inner: ProfiledPool {
                pool,
                contains_worker: |p| p.current_thread_index().is_some(),
                session,
            },
            lifecycle,
        }
    }

    /// Borrows the underlying Rayon thread pool.
    #[must_use]
    pub fn pool(&self) -> &ThreadPool {
        &self.inner.pool
    }

    /// Shuts down the pool, waits for worker exit events, and flushes outputs.
    ///
    /// # Errors
    /// Reports outstanding jobs or the first sampling or write failure.
    pub fn finish(self) -> io::Result<()> {
        if self.inner.pool.current_thread_index().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "cannot wait for the current worker to exit",
            ));
        }
        let ProfiledPool { pool, session, .. } = self.inner;
        drop(pool);
        if let Some(lifecycle) = self.lifecycle {
            lifecycle.wait_exited();
        }
        Session::finish(session)
    }
}

impl std::ops::Deref for OwnedProfiledPool {
    type Target = ProfiledPool<ThreadPool>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<P: std::borrow::Borrow<ThreadPool>> ProfiledPool<P> {
    /// Runs two labeled join branches inside this pool using `join_context`.
    ///
    /// Entering this pool first ensures `migrated` reports stealing within
    /// this pool rather than external injection.
    pub fn join<A, B, RA, RB>(&self, label: &str, left: A, right: B) -> (RA, RB)
    where
        A: FnOnce() -> RA + Send,
        B: FnOnce() -> RB + Send,
        RA: Send,
        RB: Send,
    {
        join_on(self.pool.borrow(), &self.session, label, left, right)
    }
}

fn join_on<A, B, RA, RB>(
    pool: &ThreadPool,
    session: &Arc<Session>,
    label: &str,
    left: A,
    right: B,
) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    if !session.enabled {
        return pool.join(left, right);
    }
    let job_label = session
        .stitch
        .as_ref()
        .and_then(|s| s.rayon_job_label(label));
    // Enter the registered pool before join_context so `FnContext::migrated()`
    // distinguishes work stealing inside this pool from external injection.
    pool.install(|| {
        let left_job = Job::new(session, label, job_label.clone(), false, false);
        let right_job = Job::new(session, label, job_label, false, false);
        rayon::join_context(
            |ctx| run_join_branch(session, left_job, pool, label, "left", ctx.migrated(), left),
            |ctx| {
                run_join_branch(
                    session,
                    right_job,
                    pool,
                    label,
                    "right",
                    ctx.migrated(),
                    right,
                )
            },
        )
    })
}

fn run_join_branch<R>(
    session: &Session,
    job: Job,
    pool: &ThreadPool,
    label: &str,
    branch: &'static str,
    migrated: bool,
    work: impl FnOnce() -> R,
) -> R {
    let pending = pool.current_thread_has_pending_tasks().unwrap_or(false);
    let _emit = JoinEvent {
        session,
        label,
        branch,
        migrated,
        pending,
        started: Instant::now(),
    };
    job.run(work)
}

struct JoinEvent<'a> {
    session: &'a Session,
    label: &'a str,
    branch: &'static str,
    migrated: bool,
    pending: bool,
    started: Instant,
}

impl Drop for JoinEvent<'_> {
    fn drop(&mut self) {
        if self.session.events.is_some() {
            let duration_ns = crate::duration_ns(self.started.elapsed());
            self.session.event(serde_json::json!({
                "kind": "join",
                "label": self.label,
                "branch": self.branch,
                "migrated": self.migrated,
                "pending": self.pending,
                "duration_ns": duration_ns,
            }));
        }
    }
}

#[derive(Default)]
struct Lifecycle {
    state: Mutex<LifecycleState>,
    ready: Condvar,
}

#[derive(Default)]
struct LifecycleState {
    session: Option<Arc<Session>>,
    failed: bool,
    expected: Option<usize>,
    exited: usize,
}

impl Lifecycle {
    fn publish(&self, session: Arc<Session>, expected: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.session = Some(session);
        state.expected = Some(expected);
        self.ready.notify_all();
    }

    fn abort(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.failed = true;
        self.ready.notify_all();
    }

    fn wait_session(&self) -> Option<Arc<Session>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.session.is_none() && !state.failed {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        state.session.clone()
    }

    fn mark_exited(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.exited += 1;
        if state.expected == Some(state.exited) {
            self.ready.notify_all();
        }
    }

    fn wait_exited(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state
            .expected
            .is_some_and(|expected| state.exited < expected)
        {
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let _ = state.session.take();
    }
}

struct ExitGuard<'a>(&'a Lifecycle);

impl Drop for ExitGuard<'_> {
    fn drop(&mut self) {
        self.0.mark_exited();
    }
}
