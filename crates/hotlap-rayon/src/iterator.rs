//! Profiling adapter for Rayon parallel iterators.

use crate::{JobLabel, ProfiledPool};
use rayon::iter::plumbing::{
    Consumer, Folder, Producer, ProducerCallback, Reducer, UnindexedConsumer,
};
use rayon::iter::{IndexedParallelIterator, ParallelIterator};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::Instant;

/// A parallel iterator that records the work and reductions Rayon executes.
///
/// Obtain one with [`ProfiledPool::profile`]. The adapter borrows its pool, so
/// it cannot be executed after that pool registration is dropped.
pub struct ProfiledIterator<'pool, I, P> {
    inner: I,
    context: Context<'pool, P>,
}

const NO_WORKER: usize = usize::MAX;

fn encode_worker(worker: Option<usize>) -> usize {
    worker.unwrap_or(NO_WORKER)
}

fn decode_worker(raw: usize) -> Option<usize> {
    (raw != NO_WORKER).then_some(raw)
}

struct Context<'pool, P> {
    pool: &'pool ProfiledPool<P>,
    job_label: Option<JobLabel>,
    label: Option<Arc<str>>,
    id: u64,
    parent: Option<u64>,
    depth: usize,
    split_worker: AtomicUsize,
}

impl<P> Context<'_, P> {
    fn can_record(&self) -> bool {
        self.pool.session.enabled && (self.pool.contains_worker)(&self.pool.pool)
    }

    fn has_events(&self) -> bool {
        self.label.is_some()
    }

    fn current_worker(&self) -> Option<usize> {
        (self.has_events() && self.can_record())
            .then(rayon::current_thread_index)
            .flatten()
    }

    fn record_split_worker(&self) -> Option<usize> {
        if !self.has_events() {
            return None;
        }
        let worker = self
            .can_record()
            .then(rayon::current_thread_index)
            .flatten();
        self.split_worker
            .store(encode_worker(worker), Ordering::Relaxed);
        worker
    }

    fn start_event(&self) -> Option<Instant> {
        (self.has_events() && self.can_record()).then(Instant::now)
    }

    fn child(&self, split_worker: Option<usize>) -> Self {
        let id = if self.has_events() {
            next_id()
        } else {
            self.id
        };
        Self {
            pool: self.pool,
            job_label: self.job_label.clone(),
            label: self.label.clone(),
            id,
            parent: Some(self.id),
            depth: self.depth.saturating_add(1),
            split_worker: AtomicUsize::new(encode_worker(split_worker)),
        }
    }

    fn emit_event(&self, mut event: serde_json::Value) {
        if let Some(split_worker) = decode_worker(self.split_worker.load(Ordering::Relaxed))
            && let Some(fields) = event.as_object_mut()
        {
            fields.insert("split_worker".into(), json!(split_worker));
        }
        self.pool.session.event(event);
    }

    fn partition(&self, items: u64, started: Instant) {
        let Some(label) = self.label.as_deref() else {
            return;
        };
        self.emit_event(json!({
            "kind": "partition",
            "label": label,
            "id": self.id,
            "parent": self.parent,
            "depth": self.depth,
            "items": items,
            "duration_ns": elapsed_ns(started),
        }));
    }

    fn execute<R>(&self, work: impl FnOnce() -> R) -> R {
        if self.can_record() {
            // Iterator partitions are aggregated under their label in HSTL.
            // Rayon partition IDs remain available in the separate JSONL log.
            self.pool.session.execute(self.job_label.as_ref(), 0, work)
        } else {
            work()
        }
    }

    fn reduce<R>(&self, work: impl FnOnce() -> R) -> R {
        if !self.can_record() {
            return work();
        }
        let Some(label) = self.label.as_deref() else {
            return self.execute(work);
        };
        let started = Instant::now();
        let result = self.execute(work);
        self.emit_event(json!({
            "kind": "reduce",
            "label": label,
            "id": self.id,
            "parent": self.parent,
            "depth": self.depth,
            "duration_ns": elapsed_ns(started),
        }));
        result
    }
}

fn next_id() -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1u64 << 48);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

impl<I, P> ParallelIterator for ProfiledIterator<'_, I, P>
where
    I: ParallelIterator,
    P: Sync,
{
    type Item = I::Item;

    fn drive_unindexed<C>(self, consumer: C) -> C::Result
    where
        C: UnindexedConsumer<Self::Item>,
    {
        if !self.context.pool.session.enabled {
            return self.inner.drive_unindexed(consumer);
        }
        self.inner.drive_unindexed(InstrumentedConsumer {
            inner: consumer,
            context: self.context,
        })
    }

    fn opt_len(&self) -> Option<usize> {
        self.inner.opt_len()
    }
}

impl<I, P> IndexedParallelIterator for ProfiledIterator<'_, I, P>
where
    I: IndexedParallelIterator,
    P: Sync,
{
    fn drive<C>(self, consumer: C) -> C::Result
    where
        C: Consumer<Self::Item>,
    {
        if !self.context.pool.session.enabled {
            return self.inner.drive(consumer);
        }
        self.inner.drive(InstrumentedConsumer {
            inner: consumer,
            context: self.context,
        })
    }

    fn len(&self) -> usize {
        self.inner.len()
    }

    fn with_producer<CB>(self, callback: CB) -> CB::Output
    where
        CB: ProducerCallback<Self::Item>,
    {
        if !self.context.pool.session.enabled {
            return self.inner.with_producer(callback);
        }
        self.inner.with_producer(InstrumentedCallback {
            callback,
            context: self.context,
        })
    }
}

struct InstrumentedConsumer<'pool, C, P> {
    inner: C,
    context: Context<'pool, P>,
}

impl<'pool, Item, C, P> Consumer<Item> for InstrumentedConsumer<'pool, C, P>
where
    C: Consumer<Item>,
    P: Sync,
{
    type Folder = InstrumentedFolder<'pool, C::Folder, P>;
    type Reducer = InstrumentedReducer<'pool, C::Reducer, P>;
    type Result = C::Result;

    fn split_at(self, index: usize) -> (Self, Self, Self::Reducer) {
        let (left, right, reducer) = self.inner.split_at(index);
        let split_worker = self.context.current_worker();
        let left_context = self.context.child(split_worker);
        let right_context = self.context.child(split_worker);
        (
            Self {
                inner: left,
                context: left_context,
            },
            Self {
                inner: right,
                context: right_context,
            },
            InstrumentedReducer {
                inner: reducer,
                context: self.context,
            },
        )
    }

    fn into_folder(self) -> Self::Folder {
        let started = self.context.start_event();
        InstrumentedFolder {
            inner: self.inner.into_folder(),
            context: self.context,
            started,
            items: 0,
            emit_partition: true,
        }
    }

    fn full(&self) -> bool {
        self.inner.full()
    }
}

impl<Item, C, P> UnindexedConsumer<Item> for InstrumentedConsumer<'_, C, P>
where
    C: UnindexedConsumer<Item>,
    P: Sync,
{
    fn split_off_left(&self) -> Self {
        let split_worker = self.context.record_split_worker();
        Self {
            inner: self.inner.split_off_left(),
            context: self.context.child(split_worker),
        }
    }

    fn to_reducer(&self) -> Self::Reducer {
        let split_worker = self.context.current_worker();
        InstrumentedReducer {
            inner: self.inner.to_reducer(),
            context: self.context.child(split_worker),
        }
    }
}

struct InstrumentedFolder<'pool, F, P> {
    inner: F,
    context: Context<'pool, P>,
    started: Option<Instant>,
    items: u64,
    emit_partition: bool,
}

impl<Item, F, P> Folder<Item> for InstrumentedFolder<'_, F, P>
where
    F: Folder<Item>,
    P: Sync,
{
    type Result = F::Result;

    fn consume(self, item: Item) -> Self {
        let Self {
            inner,
            context,
            started,
            items,
            emit_partition,
        } = self;
        Self {
            inner: inner.consume(item),
            context,
            started,
            items: items.saturating_add(1),
            emit_partition,
        }
    }

    fn consume_iter<I>(self, iter: I) -> Self
    where
        I: IntoIterator<Item = Item>,
    {
        let Self {
            inner,
            context,
            started,
            items,
            emit_partition,
        } = self;
        if !context.can_record() {
            return Self {
                inner: inner.consume_iter(iter),
                context,
                started,
                items,
                emit_partition,
            };
        }

        let mut count = 0u64;
        let inner = if started.is_some() {
            context.execute(|| {
                inner.consume_iter(iter.into_iter().inspect(|_| {
                    count = count.saturating_add(1);
                }))
            })
        } else {
            context.execute(|| inner.consume_iter(iter))
        };
        Self {
            inner,
            context,
            started,
            items: items.saturating_add(count),
            emit_partition,
        }
    }

    fn complete(self) -> Self::Result {
        let result = self.inner.complete();
        if self.emit_partition
            && let Some(started) = self.started
        {
            self.context.partition(self.items, started);
        }
        result
    }

    fn full(&self) -> bool {
        self.inner.full()
    }
}

struct InstrumentedReducer<'pool, R, P> {
    inner: R,
    context: Context<'pool, P>,
}

impl<Result, R, P> Reducer<Result> for InstrumentedReducer<'_, R, P>
where
    R: Reducer<Result>,
    P: Sync,
{
    fn reduce(self, left: Result, right: Result) -> Result {
        self.context.reduce(|| self.inner.reduce(left, right))
    }
}

struct InstrumentedCallback<'pool, CB, P> {
    callback: CB,
    context: Context<'pool, P>,
}

impl<Item, CB, P> ProducerCallback<Item> for InstrumentedCallback<'_, CB, P>
where
    CB: ProducerCallback<Item>,
    P: Sync,
{
    type Output = CB::Output;

    fn callback<ProducerType>(self, producer: ProducerType) -> Self::Output
    where
        ProducerType: Producer<Item = Item>,
    {
        self.callback.callback(InstrumentedProducer {
            inner: producer,
            context: self.context,
        })
    }
}

struct InstrumentedProducer<'pool, P, Pool> {
    inner: P,
    context: Context<'pool, Pool>,
}

impl<ProducerType, Pool> Producer for InstrumentedProducer<'_, ProducerType, Pool>
where
    ProducerType: Producer,
    Pool: Sync,
{
    type Item = ProducerType::Item;
    type IntoIter = ProducerType::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.inner.into_iter()
    }

    fn min_len(&self) -> usize {
        self.inner.min_len()
    }

    fn max_len(&self) -> usize {
        self.inner.max_len()
    }

    fn split_at(self, index: usize) -> (Self, Self) {
        let Self { inner, context } = self;
        let (left, right) = inner.split_at(index);
        let split_worker = context.current_worker();
        (
            Self {
                inner: left,
                context: context.child(split_worker),
            },
            Self {
                inner: right,
                context: context.child(split_worker),
            },
        )
    }

    fn fold_with<F>(self, folder: F) -> F
    where
        F: Folder<Self::Item>,
    {
        let Self { inner, context } = self;
        if !context.can_record() {
            return inner.fold_with(folder);
        }
        let started = context.has_events().then(Instant::now);
        let folder = InstrumentedFolder {
            inner: folder,
            context,
            started,
            items: 0,
            emit_partition: false,
        };
        let folder = inner.fold_with(folder);
        if let Some(started) = folder.started {
            folder.context.partition(folder.items, started);
        }
        folder.inner
    }
}

impl<P> ProfiledPool<P> {
    /// Profiles a parallel iterator's partitions and reduction work.
    pub fn profile<'pool, I>(&'pool self, label: &str, iter: I) -> ProfiledIterator<'pool, I, P>
    where
        I: ParallelIterator,
        P: Sync,
    {
        let has_events = self.session.events.is_some();
        ProfiledIterator {
            inner: iter,
            context: Context {
                pool: self,
                label: has_events.then(|| Arc::from(label)),
                job_label: self.label(label),
                id: if has_events { next_id() } else { 0 },
                parent: None,
                depth: 0,
                split_worker: AtomicUsize::new(NO_WORKER),
            },
        }
    }
}
