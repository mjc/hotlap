//! Collect stable wrapper observations separately from instrumented scheduler events.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use super::rayon_offcpu::{self, Wait};
use crate::artifacts::ArtifactLayout;
use crate::folded::printable_field;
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
}

#[derive(Debug, Default, Serialize)]
pub struct Pool {
    name: String,
    num_workers: Option<u64>,
    available_parallelism: Option<u64>,
    workers: BTreeMap<u64, Worker>,
    operations: BTreeMap<String, Operation>,
    local_queue_observations: u64,
    local_queue_nonempty: u64,
}

#[derive(Debug, Default, Serialize)]
struct Worker {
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
    cpu_ns: Option<u64>,
    runnable_delay_ns: Option<u64>,
    timeslices: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    os_capture: Option<Wait>,
}

#[derive(Debug, Default, Serialize)]
struct Operation {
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
}

#[derive(Deserialize)]
struct SchedulerEvent {
    kind: String,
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
    fn observe(&mut self, e: Event) -> io::Result<()> {
        let pool = self.pools.entry(e.pool_id).or_default();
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
                let label = printable_field(label);
                if op.join_branches > 0 {
                    let _ = writeln!(
                        out,
                        "  {label}  {} of {} join branches migrated, {} ns on migrated branches",
                        op.migrated_branches, op.join_branches, op.migrated_ns
                    );
                }
                if let Some(min) = op.min_items {
                    let _ = writeln!(
                        out,
                        "  {label}  {} items in {} partitions ({min}..{} items), depth {}, longest {} ns, {} reductions took {} ns",
                        op.items,
                        op.partitions,
                        op.max_items,
                        op.max_depth,
                        op.longest_partition_ns,
                        op.reductions,
                        op.reduction_ns
                    );
                }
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
        out
    }
}

fn read_lines<T: serde::de::DeserializeOwned>(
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
        summary.truncated_tail |= read_lines(&scheduler, |e: SchedulerEvent| {
            *summary.scheduler_events.entry(e.kind).or_default() += 1;
            Ok(())
        })?;
    }
    if summary.pools.is_empty() && summary.scheduler_events.is_empty() && !summary.truncated_tail {
        return Ok(None);
    }
    if dual {
        summary.correlate(&ArtifactLayout::new(layout.root().join("os_threads")));
    }
    Ok(Some(summary))
}
