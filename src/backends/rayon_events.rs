//! Collect stable wrapper observations separately from instrumented scheduler events.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use super::rayon_offcpu::{self, Wait};
use super::{rayon_scheduler, runtime_metrics::ratio_percent, task_stitch::DurationSketch};
use crate::artifacts::ArtifactLayout;
use crate::folded::{printable_field, task_frame};
use serde::{Deserialize, Serialize};

pub(crate) const LOGS: [(&str, &str); 2] = [
    ("HOTLAP_RAYON_LOG", "rayon.jsonl"),
    ("HOTLAP_RAYON_SCHEDULER_LOG", "rayon-scheduler.jsonl"),
];

#[derive(Debug, Default, Serialize)]
pub struct RayonSummary {
    pub pools: BTreeMap<String, Pool>,
    pub scheduler_events: BTreeMap<String, u64>,
    pub truncated_tail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduler: Option<rayon_scheduler::SchedulerSummary>,
}

#[derive(Debug, Default, Serialize)]
pub struct Pool {
    name: String,
    pub(super) num_workers: Option<u64>,
    pub(super) available_parallelism: Option<u64>,
    pub(super) workers: BTreeMap<u64, Worker>,
    operations: BTreeMap<String, Operation>,
    pub(super) local_queue_observations: u64,
    pub(super) local_queue_nonempty: u64,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct Worker {
    index: Option<u64>,
    started: bool,
    exited: bool,
    items: u64,
    partitions: u64,
    join_branches: u64,
    migrated_branches: u64,
    #[serde(skip)]
    baseline: Option<(u64, Counters)>,
    observed_window_ns: Option<u64>,
    pub(super) cpu_ns: Option<u64>,
    pub(super) runnable_delay_ns: Option<u64>,
    timeslices: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    os_capture: Option<Wait>,
}

#[derive(Debug, Default, Serialize)]
struct Operation {
    #[serde(skip_serializing_if = "Distribution::empty")]
    queue_ns: Distribution,
    #[serde(skip_serializing_if = "Distribution::empty")]
    execution_ns: Distribution,
    #[serde(skip_serializing_if = "Distribution::empty")]
    partition_items: Distribution,
    #[serde(skip_serializing_if = "Distribution::empty")]
    partition_duration_ns: Distribution,
    external_submissions: u64,
    panicked: u64,
    cancelled: u64,
    known_split_workers: u64,
    migrated_partitions: u64,
    reduction_percent: Option<f64>,
    partitions: u64,
    items: u64,
    min_items: Option<u64>,
    max_items: u64,
    max_depth: u64,
    partition_ns: u64,
    longest_partition_ns: u64,
    reductions: u64,
    reduction_ns: u64,
    join_branches: u64,
    migrated_branches: u64,
    branch_ns: u64,
    migrated_ns: u64,
}

#[derive(Debug, Default, Deserialize)]
struct Counters {
    cpu_ns: Option<u64>,
    runnable_delay_ns: Option<u64>,
    timeslices: Option<u64>,
}

#[derive(Deserialize)]
struct Event {
    kind: String,
    pool_id: String,
    unix_ns: u64,
    tid: u64,
    name: Option<String>,
    workers: Option<u64>,
    available_parallelism: Option<u64>,
    worker: Option<u64>,
    pending: Option<bool>,
    os: Option<Counters>,
    label: Option<String>,
    migrated: Option<bool>,
    duration_ns: Option<u64>,
    items: Option<u64>,
    depth: Option<u64>,
    queue_ns: Option<u64>,
    external: Option<bool>,
    status: Option<String>,
    split_worker: Option<u64>,
}

#[derive(Debug, Default, Serialize)]
struct Distribution {
    #[serde(skip)]
    sketch: Option<DurationSketch>,
    count: usize,
    total: u128,
    p50: u64,
    p95: u64,
    p99: u64,
    max: u64,
}

impl Distribution {
    fn record(&mut self, n: u64) {
        self.sketch
            .get_or_insert_with(|| DurationSketch::new(0))
            .record(n, &[], u64::MAX);
    }
    fn empty(&self) -> bool {
        self.count == 0
    }
    fn finish(&mut self) {
        let Some(sketch) = self.sketch.take() else {
            return;
        };
        let stats = sketch.into_stats(&[]);
        self.count = stats.count;
        self.total = stats.total_busy_ns;
        self.p50 = stats.p50_ns;
        self.p95 = stats.p95_ns;
        self.p99 = stats.p99_ns;
        self.max = stats.max_ns;
    }
}

impl Operation {
    fn write_text(&self, out: &mut String, label: &str) {
        let label = printable_field(label);
        for (name, d) in [
            ("queue delay", &self.queue_ns),
            ("execution", &self.execution_ns),
            ("partition time", &self.partition_duration_ns),
        ] {
            if !d.empty() {
                let _ = writeln!(
                    out,
                    "  {label}  {name} ({} observations) p50 {} ns, p95 {} ns, p99 {} ns, max {} ns",
                    d.count, d.p50, d.p95, d.p99, d.max
                );
            }
        }
        if !self.execution_ns.empty() || self.cancelled > 0 {
            let _ = writeln!(
                out,
                "  {label}  {} external submissions, {} panicked, {} cancelled",
                self.external_submissions, self.panicked, self.cancelled
            );
        }
        if self.join_branches > 0 {
            let _ = writeln!(
                out,
                "  {label}  {} of {} join branches migrated, {} ns on migrated branches",
                self.migrated_branches, self.join_branches, self.migrated_ns
            );
        }
        if let Some(min) = self.min_items {
            let _ = writeln!(
                out,
                "  {label}  {} items in {} partitions ({min}..{} items), depth {}, longest {} ns, {} reductions took {} ns",
                self.items,
                self.partitions,
                self.max_items,
                self.max_depth,
                self.longest_partition_ns,
                self.reductions,
                self.reduction_ns
            );
            let sizes = &self.partition_items;
            let _ = write!(
                out,
                "    items per partition p50 {}, p95 {}",
                sizes.p50, sizes.p95
            );
            if self.known_split_workers > 0 {
                let _ = write!(
                    out,
                    ", {} of {} ran on a different worker from the split",
                    self.migrated_partitions, self.known_split_workers
                );
            }
            if let Some(percent) = self.reduction_percent {
                let _ = write!(
                    out,
                    ", reductions {percent:.1}% of partition and reduction time"
                );
            }
            out.push('\n');
        }
    }

    fn finish(&mut self) {
        self.queue_ns.finish();
        self.execution_ns.finish();
        self.partition_items.finish();
        self.partition_duration_ns.finish();
        let total = self.partition_ns.saturating_add(self.reduction_ns);
        self.reduction_percent = (total > 0).then(|| ratio_percent(self.reduction_ns, total));
    }
    fn job(&mut self, e: &Event) -> io::Result<()> {
        self.external_submissions += u64::from(e.external == Some(true));
        match e.status.as_deref() {
            Some("cancelled") => {
                self.cancelled += 1;
                return Ok(());
            }
            Some("panicked") => self.panicked += 1,
            Some("completed") => (),
            _ => return Err(invalid("missing or invalid Rayon job status")),
        }
        self.execution_ns.record(
            e.duration_ns
                .ok_or_else(|| invalid("missing Rayon job duration"))?,
        );
        if let Some(delay) = e.queue_ns {
            self.queue_ns.record(delay);
        }
        Ok(())
    }
}

fn delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    after?.checked_sub(before?)
}

impl Worker {
    fn sample(&mut self, time: u64, counters: Counters) {
        let Some((start, first)) = &self.baseline else {
            self.baseline = Some((time, counters));
            return;
        };
        self.observed_window_ns = time.checked_sub(*start);
        self.cpu_ns = delta(first.cpu_ns, counters.cpu_ns);
        self.runnable_delay_ns = delta(first.runnable_delay_ns, counters.runnable_delay_ns);
        self.timeslices = delta(first.timeslices, counters.timeslices);
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

impl RayonSummary {
    fn observe(&mut self, mut e: Event) -> io::Result<()> {
        let pool = self
            .pools
            .entry(std::mem::take(&mut e.pool_id))
            .or_default();
        if e.kind == "pool" {
            pool.name = e.name.unwrap_or_default();
            pool.num_workers = e.workers;
            pool.available_parallelism = e.available_parallelism;
            return Ok(());
        }
        if let Some(pending) = e.pending {
            pool.local_queue_observations += 1;
            pool.local_queue_nonempty += u64::from(pending);
        }
        if e.kind == "job" {
            let label = e
                .label
                .take()
                .ok_or_else(|| invalid("missing Rayon job label"))?;
            return pool.operations.entry(label).or_default().job(&e);
        }
        let worker = pool.workers.entry(e.tid).or_default();
        worker.index = e.worker;
        if let Some(os) = e.os {
            worker.sample(e.unix_ns, os);
        }
        match e.kind.as_str() {
            "worker_start" => worker.started = true,
            "worker_exit" => worker.exited = true,
            "partition" | "reduce" | "join" => {
                let op = pool
                    .operations
                    .entry(
                        e.label
                            .ok_or_else(|| invalid("missing Rayon operation label"))?,
                    )
                    .or_default();
                let ns = e
                    .duration_ns
                    .ok_or_else(|| invalid("missing Rayon duration"))?;
                match e.kind.as_str() {
                    "join" => {
                        op.join_branches += 1;
                        worker.join_branches += 1;
                        op.branch_ns = op.branch_ns.saturating_add(ns);
                        if e.migrated == Some(true) {
                            op.migrated_branches += 1;
                            worker.migrated_branches += 1;
                            op.migrated_ns = op.migrated_ns.saturating_add(ns);
                        }
                    }
                    "partition" => {
                        let items = e.items.ok_or_else(|| invalid("missing Rayon item count"))?;
                        op.partition_items.record(items);
                        op.partition_duration_ns.record(ns);
                        if let (Some(from), Some(to)) = (e.split_worker, e.worker) {
                            op.known_split_workers += 1;
                            op.migrated_partitions += u64::from(from != to);
                        }
                        op.partitions += 1;
                        worker.partitions += 1;
                        worker.items = worker.items.saturating_add(items);
                        op.items = op.items.saturating_add(items);
                        op.min_items = Some(op.min_items.map_or(items, |n| n.min(items)));
                        op.max_items = op.max_items.max(items);
                        op.max_depth = op.max_depth.max(e.depth.unwrap_or_default());
                        op.partition_ns = op.partition_ns.saturating_add(ns);
                        op.longest_partition_ns = op.longest_partition_ns.max(ns);
                    }
                    _ => {
                        op.reductions += 1;
                        op.reduction_ns = op.reduction_ns.saturating_add(ns);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn correlate(&mut self, layout: &ArtifactLayout) {
        let mut seen = BTreeSet::new();
        let mut waits = rayon_offcpu::by_tid(layout);
        for tid in self.pools.values().flat_map(|p| p.workers.keys()) {
            if !seen.insert(*tid) {
                waits.remove(tid);
            }
        }
        for pool in self.pools.values_mut() {
            for (tid, worker) in &mut pool.workers {
                worker.os_capture = waits.remove(tid);
            }
        }
    }

    pub(super) fn text(&self) -> String {
        let mut out = String::from("\nRayon observations\n");
        for (id, pool) in &self.pools {
            let _ = writeln!(
                out,
                "Pool {} ({})",
                printable_field(&pool.name),
                printable_field(id)
            );
            if let (Some(n), Some(cpus)) = (pool.num_workers, pool.available_parallelism) {
                let _ = writeln!(out, "  {n} workers, {cpus} available CPUs");
                if n > cpus {
                    out.push_str("  More workers than available CPUs. Check runnable delay before reducing the pool.\n");
                }
            }
            if pool.local_queue_observations > 0 {
                let _ = writeln!(
                    out,
                    "  Local work pending at {} of {} observations",
                    pool.local_queue_nonempty, pool.local_queue_observations
                );
            }
            for (label, op) in &pool.operations {
                op.write_text(&mut out, label);
            }
            for (tid, w) in &pool.workers {
                let _ = write!(
                    out,
                    "  TID {tid}  {} items, {} join branches",
                    w.items, w.join_branches
                );
                if let Some(ns) = w.cpu_ns {
                    let _ = write!(out, ", CPU {ns} ns");
                }
                if let Some(ns) = w.runnable_delay_ns {
                    let _ = write!(out, ", runnable delay {ns} ns");
                }
                if let Some(wait) = &w.os_capture {
                    let _ = write!(out, ", OS capture blocked {} ns", wait.blocked_ns);
                }
                out.push('\n');
            }
        }
        if !self.scheduler_events.is_empty() {
            out.push_str("Observed scheduler events\n");
            for (kind, count) in &self.scheduler_events {
                let _ = writeln!(out, "  {} {count}", printable_field(kind));
            }
        }
        if let Some(scheduler) = &self.scheduler {
            out.push_str(&scheduler.text());
        }
        out
    }

    pub(super) fn has_delay(&self) -> bool {
        self.pools
            .values()
            .flat_map(|p| p.operations.values())
            .any(|op| !op.queue_ns.empty())
            || self
                .scheduler
                .as_ref()
                .is_some_and(rayon_scheduler::SchedulerSummary::has_delay)
    }

    pub(super) fn write_views(&self, layout: &ArtifactLayout) -> io::Result<()> {
        use crate::summary::rayon_views::{
            STACKS_RAYON_CRITICAL_FOLDED, STACKS_RAYON_QUEUE_FOLDED,
        };
        let mut queue = String::new();
        for (id, pool) in &self.pools {
            for (label, op) in &pool.operations {
                if op.queue_ns.total > 0 {
                    let ns = u64::try_from(op.queue_ns.total)
                        .map_err(|_| invalid("Rayon queue time exceeds folded weight range"))?;
                    let _ = writeln!(queue, "{};{} {ns}", task_frame(id), task_frame(label));
                }
            }
        }
        if !queue.is_empty() {
            std::fs::write(layout.root().join(STACKS_RAYON_QUEUE_FOLDED), queue)?;
        }
        if let Some(path) = self
            .scheduler
            .as_ref()
            .and_then(rayon_scheduler::SchedulerSummary::folded_critical_path)
        {
            std::fs::write(layout.root().join(STACKS_RAYON_CRITICAL_FOLDED), path)?;
        }
        Ok(())
    }
}

pub(super) fn read_lines<T: serde::de::DeserializeOwned>(
    path: &Path,
    mut observe: impl FnMut(T) -> io::Result<()>,
) -> io::Result<bool> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(false);
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(&buf) {
            Ok(event) => observe(event)?,
            Err(e) if e.is_eof() && !buf.ends_with(b"\n") => return Ok(true),
            Err(e) => return Err(invalid(&format!("{}: {e}", path.display()))),
        }
    }
}

pub(super) fn load(layout: &ArtifactLayout, dual: bool) -> io::Result<Option<RayonSummary>> {
    let [events, scheduler] = LOGS.map(|(_, file)| layout.raw_profile(file));
    let mut summary = RayonSummary::default();
    if events.is_file() {
        summary.truncated_tail = read_lines(&events, |e| summary.observe(e))?;
    }
    if scheduler.is_file() {
        let mut trace = rayon_scheduler::load(&scheduler)?;
        summary.truncated_tail |= trace.truncated_tail;
        summary.scheduler_events = std::mem::take(&mut trace.counts);
        summary.scheduler = Some(trace);
    }
    for pool in summary.pools.values_mut() {
        for op in pool.operations.values_mut() {
            op.finish();
        }
    }
    if summary.pools.is_empty() && summary.scheduler_events.is_empty() && !summary.truncated_tail {
        return Ok(None);
    }
    if dual {
        summary.correlate(&ArtifactLayout::new(layout.root().join("os_threads")));
    }
    Ok(Some(summary))
}
