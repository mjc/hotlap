//! Reader and summarizer for `HOTLAP_RUNTIME_METRICS_LOG` JSONL sidecar files.
//!
//! The runtime writes one JSON object per line, and each object captures a
//! [`RuntimeMetricsSnapshot`] of an executor: live task count, global queue
//! depth, per-worker busy and park counters, and optional `runtime_id` /
//! `runtime_name` tags. This module parses that log, tolerates a truncated
//! final line, groups snapshots per runtime so worker indices never collide
//! across sharded executors, and derives utilization and queue observations
//! without depending on the runtime crate.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::folded::printable_field;

pub const RUNTIME_METRICS_LOG_ENV: &str = "HOTLAP_RUNTIME_METRICS_LOG";
pub const RUNTIME_METRICS_LOG_FILE: &str = "profile.raw.runtime-metrics.jsonl";

/// Schema version understood by this reader.
const SUPPORTED_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkerMetricsSnapshot {
    pub worker: usize,
    #[serde(default)]
    pub total_busy_ns: Option<u64>,
    #[serde(default)]
    pub park_count: Option<u64>,
    #[serde(default)]
    pub park_unpark_count: Option<u64>,
}

#[allow(clippy::module_name_repetitions)] // The log format is named after its module.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RuntimeMetricsSnapshot {
    pub schema_version: u32,
    pub unix_ns: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_name: Option<String>,
    pub num_workers: usize,
    pub num_alive_tasks: usize,
    pub global_queue_depth: usize,
    #[serde(default)]
    pub workers: Vec<WorkerMetricsSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerUtilizationSummary {
    pub worker: usize,
    pub busy_ns_delta: u64,
    pub utilization_percent: Option<f64>,
    pub park_delta: Option<u64>,
    pub park_unpark_delta: Option<u64>,
}

#[allow(clippy::module_name_repetitions)] // The summary is named after its module.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerRuntimeMetricsSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_name: Option<String>,
    pub snapshot_count: usize,
    pub window_ns: u64,
    pub num_workers: usize,
    pub first_alive_tasks: usize,
    pub last_alive_tasks: usize,
    pub peak_alive_tasks: usize,
    pub first_global_queue_depth: usize,
    pub last_global_queue_depth: usize,
    pub peak_global_queue_depth: usize,
    pub avg_worker_utilization_percent: Option<f64>,
    pub busiest_worker_utilization_percent: Option<f64>,
    pub least_busy_worker_utilization_percent: Option<f64>,
    pub workers: Vec<WorkerUtilizationSummary>,
    pub observations: Vec<String>,
}

#[allow(clippy::module_name_repetitions)] // The summary is named after its module.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuntimeMetricsSummary {
    pub snapshot_count: usize,
    pub truncated_tail_dropped: bool,
    pub window_ns: u64,
    pub num_workers: usize,
    pub first_alive_tasks: usize,
    pub last_alive_tasks: usize,
    pub peak_alive_tasks: usize,
    pub first_global_queue_depth: usize,
    pub last_global_queue_depth: usize,
    pub peak_global_queue_depth: usize,
    pub avg_worker_utilization_percent: Option<f64>,
    pub busiest_worker_utilization_percent: Option<f64>,
    pub least_busy_worker_utilization_percent: Option<f64>,
    pub workers: Vec<WorkerUtilizationSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<PerRuntimeMetricsSummary>,
    pub observations: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RuntimeKey(Option<String>);

impl Ord for RuntimeKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.0, &other.0) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(a), Some(b)) => match (a.parse::<u128>(), b.parse::<u128>()) {
                (Ok(na), Ok(nb)) => na.cmp(&nb).then_with(|| a.cmp(b)),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                (Err(_), Err(_)) => a.cmp(b),
            },
        }
    }
}

impl PartialOrd for RuntimeKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a runtime metrics JSONL document.
///
/// Blank lines are ignored, and a single truncated trailing line is dropped.
///
/// # Errors
///
/// Returns an error when the input contains no snapshots, a malformed line, or
/// an unsupported `schema_version`.
pub fn parse_runtime_metrics_jsonl(input: &str) -> Result<Vec<RuntimeMetricsSnapshot>, String> {
    parse_runtime_metrics_jsonl_with_status(input)
        .map(|(snapshots, _truncated_tail_dropped)| snapshots)
}

/// Parses a runtime metrics JSONL document and reports whether a truncated
/// trailing line was dropped.
///
/// # Errors
///
/// Returns an error when the input contains no snapshots, a malformed line, or
/// an unsupported `schema_version`.
pub fn parse_runtime_metrics_jsonl_with_status(
    input: &str,
) -> Result<(Vec<RuntimeMetricsSnapshot>, bool), String> {
    let mut snapshots = Vec::new();
    let mut truncated_tail_dropped = false;
    let mut line_no = 0_usize;

    for raw_line in input.split_inclusive('\n') {
        line_no += 1;
        let has_newline = raw_line.ends_with('\n');
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<RuntimeMetricsSnapshot>(trimmed) {
            Ok(snapshot) => {
                if snapshot.schema_version != SUPPORTED_SCHEMA_VERSION {
                    return Err(format!(
                        "line {line_no}: unsupported runtime metrics schema_version {} (expected {SUPPORTED_SCHEMA_VERSION})",
                        snapshot.schema_version
                    ));
                }
                snapshots.push(snapshot);
            }
            Err(error) if !has_newline && error.is_eof() => {
                truncated_tail_dropped = true;
                break;
            }
            Err(error) => {
                return Err(format!(
                    "line {line_no}: invalid runtime metrics JSON: {error}"
                ));
            }
        }
    }

    if snapshots.is_empty() {
        return Err("runtime metrics log contained no snapshots".to_owned());
    }
    Ok((snapshots, truncated_tail_dropped))
}

/// Reads and summarizes a runtime metrics JSONL sidecar at `path`.
///
/// # Errors
///
/// Returns an error when the file cannot be read or its contents cannot be
/// parsed or summarized.
pub fn summarize_runtime_metrics_path(path: &Path) -> Result<RuntimeMetricsSummary, String> {
    let input = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "failed to read runtime metrics log {}: {error}",
            path.display()
        )
    })?;
    let (snapshots, truncated_tail_dropped) = parse_runtime_metrics_jsonl_with_status(&input)?;
    summarize_runtime_metrics_snapshots(&snapshots, truncated_tail_dropped)
}

/// Summarizes parsed runtime metrics snapshots.
///
/// Snapshots are grouped by `runtime_id` (legacy untagged lines share a single
/// default group) so worker indices never collide across multiple runtimes in
/// one process. Within each group, worker utilization is derived from the
/// busy-time counters of the first and last snapshot for each worker id.
///
/// When only one group is present, top-level fields reflect that runtime
/// directly. When multiple runtimes are present, per-runtime details live in
/// `runtimes`, top-level `workers` is left empty to avoid index collisions,
/// worker counts and task/queue snapshots are summed across runtimes, and
/// utilization statistics span all observed workers.
///
/// # Errors
///
/// Returns an error when `snapshots` is empty.
pub fn summarize_runtime_metrics_snapshots(
    snapshots: &[RuntimeMetricsSnapshot],
    truncated_tail_dropped: bool,
) -> Result<RuntimeMetricsSummary, String> {
    if snapshots.is_empty() {
        return Err("cannot summarize an empty runtime metrics log".to_owned());
    }

    let mut groups: BTreeMap<RuntimeKey, Vec<&RuntimeMetricsSnapshot>> = BTreeMap::new();
    for snapshot in snapshots {
        groups
            .entry(RuntimeKey(snapshot.runtime_id.clone()))
            .or_default()
            .push(snapshot);
    }

    if groups.len() == 1
        && let Some((_, group)) = groups.pop_first()
    {
        return Ok(summarize_single_runtime(&group, truncated_tail_dropped));
    }

    let min_unix_ns = snapshots
        .iter()
        .map(|snapshot| snapshot.unix_ns)
        .min()
        .unwrap_or(0);
    let max_unix_ns = snapshots
        .iter()
        .map(|snapshot| snapshot.unix_ns)
        .max()
        .unwrap_or(min_unix_ns);
    let window_ns = u64::try_from(max_unix_ns.saturating_sub(min_unix_ns)).unwrap_or(u64::MAX);

    let mut runtimes = Vec::with_capacity(groups.len());
    let mut all_utilizations = Vec::new();
    let mut num_workers = 0_usize;
    let mut first_alive_tasks = 0_usize;
    let mut last_alive_tasks = 0_usize;
    let mut peak_alive_tasks = 0_usize;
    let mut first_global_queue_depth = 0_usize;
    let mut last_global_queue_depth = 0_usize;
    let mut peak_global_queue_depth = 0_usize;

    for group in groups.into_values() {
        let (per_runtime, utilizations) = summarize_group(&group);
        num_workers = num_workers.saturating_add(per_runtime.num_workers);
        first_alive_tasks = first_alive_tasks.saturating_add(per_runtime.first_alive_tasks);
        last_alive_tasks = last_alive_tasks.saturating_add(per_runtime.last_alive_tasks);
        peak_alive_tasks = peak_alive_tasks.saturating_add(per_runtime.peak_alive_tasks);
        first_global_queue_depth =
            first_global_queue_depth.saturating_add(per_runtime.first_global_queue_depth);
        last_global_queue_depth =
            last_global_queue_depth.saturating_add(per_runtime.last_global_queue_depth);
        peak_global_queue_depth =
            peak_global_queue_depth.saturating_add(per_runtime.peak_global_queue_depth);
        all_utilizations.extend(utilizations);
        runtimes.push(per_runtime);
    }

    let avg_worker_utilization_percent = average(&all_utilizations);
    let busiest_worker_utilization_percent = all_utilizations.iter().copied().reduce(f64::max);
    let least_busy_worker_utilization_percent = all_utilizations.iter().copied().reduce(f64::min);

    let mut summary = RuntimeMetricsSummary {
        snapshot_count: snapshots.len(),
        truncated_tail_dropped,
        window_ns,
        num_workers,
        first_alive_tasks,
        last_alive_tasks,
        peak_alive_tasks,
        first_global_queue_depth,
        last_global_queue_depth,
        peak_global_queue_depth,
        avg_worker_utilization_percent,
        busiest_worker_utilization_percent,
        least_busy_worker_utilization_percent,
        workers: Vec::new(),
        runtimes,
        observations: Vec::new(),
    };
    summary.observations = build_multi_observations(&summary, &all_utilizations);
    Ok(summary)
}

fn summarize_single_runtime(
    group: &[&RuntimeMetricsSnapshot],
    truncated_tail_dropped: bool,
) -> RuntimeMetricsSummary {
    let (per_runtime, utilizations) = summarize_group(group);
    let first = group[0];
    let last = group[group.len() - 1];
    let has_identity = per_runtime.runtime_id.is_some() || per_runtime.runtime_name.is_some();
    let mut summary = RuntimeMetricsSummary {
        snapshot_count: per_runtime.snapshot_count,
        truncated_tail_dropped,
        window_ns: per_runtime.window_ns,
        num_workers: per_runtime.num_workers,
        first_alive_tasks: per_runtime.first_alive_tasks,
        last_alive_tasks: per_runtime.last_alive_tasks,
        peak_alive_tasks: per_runtime.peak_alive_tasks,
        first_global_queue_depth: per_runtime.first_global_queue_depth,
        last_global_queue_depth: per_runtime.last_global_queue_depth,
        peak_global_queue_depth: per_runtime.peak_global_queue_depth,
        avg_worker_utilization_percent: per_runtime.avg_worker_utilization_percent,
        busiest_worker_utilization_percent: per_runtime.busiest_worker_utilization_percent,
        least_busy_worker_utilization_percent: per_runtime.least_busy_worker_utilization_percent,
        workers: per_runtime.workers.clone(),
        runtimes: if has_identity {
            vec![per_runtime]
        } else {
            Vec::new()
        },
        observations: Vec::new(),
    };
    summary.observations = build_single_observations(&summary, first, last, &utilizations);
    summary
}

fn summarize_group(group: &[&RuntimeMetricsSnapshot]) -> (PerRuntimeMetricsSummary, Vec<f64>) {
    let first = group[0];
    let last = group[group.len() - 1];
    let window_ns = u64::try_from(last.unix_ns.saturating_sub(first.unix_ns)).unwrap_or(u64::MAX);
    let peak_alive_tasks = group
        .iter()
        .map(|snapshot| snapshot.num_alive_tasks)
        .max()
        .unwrap_or(first.num_alive_tasks);
    let peak_global_queue_depth = group
        .iter()
        .map(|snapshot| snapshot.global_queue_depth)
        .max()
        .unwrap_or(first.global_queue_depth);
    let runtime_name = group
        .iter()
        .find_map(|snapshot| snapshot.runtime_name.clone());

    let (workers, utilizations) = summarize_workers(first, last, window_ns);
    let avg_worker_utilization_percent = average(&utilizations);
    let busiest_worker_utilization_percent = utilizations.iter().copied().reduce(f64::max);
    let least_busy_worker_utilization_percent = utilizations.iter().copied().reduce(f64::min);

    let mut per_runtime = PerRuntimeMetricsSummary {
        runtime_id: first.runtime_id.clone(),
        runtime_name,
        snapshot_count: group.len(),
        window_ns,
        num_workers: first.num_workers,
        first_alive_tasks: first.num_alive_tasks,
        last_alive_tasks: last.num_alive_tasks,
        peak_alive_tasks,
        first_global_queue_depth: first.global_queue_depth,
        last_global_queue_depth: last.global_queue_depth,
        peak_global_queue_depth,
        avg_worker_utilization_percent,
        busiest_worker_utilization_percent,
        least_busy_worker_utilization_percent,
        workers,
        observations: Vec::new(),
    };
    per_runtime.observations = build_runtime_observations(
        per_runtime.window_ns,
        first,
        last,
        per_runtime.peak_alive_tasks,
        per_runtime.peak_global_queue_depth,
        per_runtime.busiest_worker_utilization_percent,
        per_runtime.least_busy_worker_utilization_percent,
        &utilizations,
    );
    (per_runtime, utilizations)
}

pub(crate) fn rayon_id(id: Option<&str>) -> bool {
    id.is_some_and(|id| id.starts_with("rayon:"))
}

impl PerRuntimeMetricsSummary {
    pub(super) fn is_rayon(&self) -> bool {
        rayon_id(self.runtime_id.as_deref())
    }
}

fn counter_names(rayon: bool) -> (&'static str, &'static str) {
    if rayon {
        ("live instrumented jobs", "pending external submissions")
    } else {
        ("alive tasks", "global queue")
    }
}

/// Renders a summary as a short human-readable report.
#[must_use]
pub fn render_runtime_metrics_text(summary: &RuntimeMetricsSummary) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "runtime metrics snapshots: {}", summary.snapshot_count);
    let _ = writeln!(
        out,
        "truncated tail dropped: {}",
        summary.truncated_tail_dropped
    );
    let _ = writeln!(out, "window: {} ns", summary.window_ns);
    if summary.runtimes.len() > 1 {
        let _ = writeln!(out, "runtimes: {}", summary.runtimes.len());
    }
    let _ = writeln!(out, "workers: {}", summary.num_workers);
    let (alive, queue) = if summary
        .runtimes
        .iter()
        .any(PerRuntimeMetricsSummary::is_rayon)
        && summary.runtimes.iter().any(|r| !r.is_rayon())
    {
        ("live tasks and jobs", "queued work across runtimes")
    } else {
        counter_names(
            summary
                .runtimes
                .first()
                .is_some_and(PerRuntimeMetricsSummary::is_rayon),
        )
    };
    let _ = writeln!(
        out,
        "{alive}: first {}, last {}, peak {}",
        summary.first_alive_tasks, summary.last_alive_tasks, summary.peak_alive_tasks
    );
    let _ = writeln!(
        out,
        "{queue}: first {}, last {}, peak {}",
        summary.first_global_queue_depth,
        summary.last_global_queue_depth,
        summary.peak_global_queue_depth
    );
    let _ = writeln!(
        out,
        "worker utilization: avg {}, busiest {}, least busy {}",
        format_percent(summary.avg_worker_utilization_percent),
        format_percent(summary.busiest_worker_utilization_percent),
        format_percent(summary.least_busy_worker_utilization_percent)
    );
    if summary.runtimes.len() > 1 {
        for runtime in &summary.runtimes {
            let (alive, queue) = counter_names(runtime.is_rayon());
            let _ = writeln!(out, "  {}:", format_runtime_label(runtime));
            let _ = writeln!(
                out,
                "    snapshots: {}, window: {} ns, workers: {}",
                runtime.snapshot_count, runtime.window_ns, runtime.num_workers
            );
            let _ = writeln!(
                out,
                "    {alive}: first {}, last {}, peak {}; {queue}: first {}, last {}, peak {}",
                runtime.first_alive_tasks,
                runtime.last_alive_tasks,
                runtime.peak_alive_tasks,
                runtime.first_global_queue_depth,
                runtime.last_global_queue_depth,
                runtime.peak_global_queue_depth
            );
            let _ = writeln!(
                out,
                "    worker utilization: avg {}, busiest {}, least busy {}",
                format_percent(runtime.avg_worker_utilization_percent),
                format_percent(runtime.busiest_worker_utilization_percent),
                format_percent(runtime.least_busy_worker_utilization_percent)
            );
            render_workers(&mut out, &runtime.workers, "      ");
            for observation in &runtime.observations {
                let _ = writeln!(out, "    - {observation}");
            }
        }
    } else {
        if let Some(runtime) = summary.runtimes.first() {
            let _ = writeln!(out, "{}", format_runtime_label(runtime));
        }
        render_workers(&mut out, &summary.workers, "  ");
    }
    if summary.observations.is_empty() {
        let _ = writeln!(out, "observations: none");
    } else {
        let _ = writeln!(out, "observations:");
        for observation in &summary.observations {
            let _ = writeln!(out, "  - {observation}");
        }
    }
    out
}

fn render_workers(out: &mut String, workers: &[WorkerUtilizationSummary], indent: &str) {
    for worker in workers {
        let utilization = match worker.utilization_percent {
            Some(percent) => format!("{percent:.2}%"),
            None => "unavailable".to_owned(),
        };
        let _ = writeln!(
            out,
            "{indent}worker {}: busy +{} ns ({utilization}), parks {}, park/unpark {}",
            worker.worker,
            worker.busy_ns_delta,
            format_delta(worker.park_delta),
            format_delta(worker.park_unpark_delta)
        );
    }
}

fn format_runtime_label(runtime: &PerRuntimeMetricsSummary) -> String {
    match (&runtime.runtime_name, &runtime.runtime_id) {
        (Some(name), Some(id)) => format!(
            "runtime {} (id {})",
            printable_field(name),
            printable_field(id)
        ),
        (Some(name), None) => format!("runtime {}", printable_field(name)),
        (None, Some(id)) => format!("runtime id {}", printable_field(id)),
        (None, None) => "runtime (untagged)".to_owned(),
    }
}

fn summarize_workers(
    first: &RuntimeMetricsSnapshot,
    last: &RuntimeMetricsSnapshot,
    window_ns: u64,
) -> (Vec<WorkerUtilizationSummary>, Vec<f64>) {
    let first_workers = worker_index(&first.workers);
    let last_workers = worker_index(&last.workers);
    let worker_ids: BTreeSet<usize> = first_workers
        .keys()
        .chain(last_workers.keys())
        .copied()
        .collect();

    let mut workers = Vec::with_capacity(worker_ids.len());
    let mut utilizations = Vec::new();
    for worker_id in worker_ids {
        let start = first_workers.get(&worker_id).copied();
        let end = last_workers.get(&worker_id).copied();
        let busy_delta = delta_option(
            start.and_then(|worker| worker.total_busy_ns),
            end.and_then(|worker| worker.total_busy_ns),
        );
        let utilization_percent = match busy_delta {
            Some(delta) if window_ns > 0 => {
                let percent = ratio_percent(delta, window_ns);
                utilizations.push(percent);
                Some(percent)
            }
            _ => None,
        };
        workers.push(WorkerUtilizationSummary {
            worker: worker_id,
            busy_ns_delta: busy_delta.unwrap_or(0),
            utilization_percent,
            park_delta: delta_option(
                start.and_then(|worker| worker.park_count),
                end.and_then(|worker| worker.park_count),
            ),
            park_unpark_delta: delta_option(
                start.and_then(|worker| worker.park_unpark_count),
                end.and_then(|worker| worker.park_unpark_count),
            ),
        });
    }
    (workers, utilizations)
}

fn worker_index(workers: &[WorkerMetricsSnapshot]) -> BTreeMap<usize, &WorkerMetricsSnapshot> {
    workers
        .iter()
        .map(|worker| (worker.worker, worker))
        .collect()
}

fn build_single_observations(
    summary: &RuntimeMetricsSummary,
    first: &RuntimeMetricsSnapshot,
    last: &RuntimeMetricsSnapshot,
    utilizations: &[f64],
) -> Vec<String> {
    let mut observations = Vec::new();
    if summary.truncated_tail_dropped {
        observations.push(
            "the log ended with a truncated trailing line; the partial snapshot was dropped"
                .to_owned(),
        );
    }
    observations.extend(build_runtime_observations(
        summary.window_ns,
        first,
        last,
        summary.peak_alive_tasks,
        summary.peak_global_queue_depth,
        summary.busiest_worker_utilization_percent,
        summary.least_busy_worker_utilization_percent,
        utilizations,
    ));
    observations
}

fn build_multi_observations(summary: &RuntimeMetricsSummary, utilizations: &[f64]) -> Vec<String> {
    let mut observations = Vec::new();
    if summary.truncated_tail_dropped {
        observations.push(
            "the log ended with a truncated trailing line; the partial snapshot was dropped"
                .to_owned(),
        );
    }
    let kind = if summary
        .runtimes
        .iter()
        .all(PerRuntimeMetricsSummary::is_rayon)
    {
        "Rayon pools"
    } else if summary
        .runtimes
        .iter()
        .any(PerRuntimeMetricsSummary::is_rayon)
    {
        "runtimes"
    } else {
        "Tokio runtimes"
    };
    observations.push(format!(
        "observed {} {kind} ({} total workers); peak task and queue totals sum per-runtime peaks",
        summary.runtimes.len(),
        summary.num_workers
    ));
    if summary.window_ns == 0 {
        observations.push(
            "all snapshots share one timestamp, so worker utilization was not computed".to_owned(),
        );
    }
    if let (Some(busiest), Some(least)) = (
        summary.busiest_worker_utilization_percent,
        summary.least_busy_worker_utilization_percent,
    ) && busiest >= 25.0
        && busiest >= 2.0 * least
    {
        observations.push(format!(
            "worker utilization is uneven across runtimes: busiest {busiest:.1}% vs least busy {least:.1}%"
        ));
    }
    if utilizations.is_empty() && summary.window_ns > 0 {
        observations.push(
            "no worker busy-time samples were available, so utilization was not computed"
                .to_owned(),
        );
    }
    observations
}

#[allow(clippy::too_many_arguments)]
fn build_runtime_observations(
    window_ns: u64,
    first: &RuntimeMetricsSnapshot,
    last: &RuntimeMetricsSnapshot,
    peak_alive_tasks: usize,
    peak_global_queue_depth: usize,
    busiest_worker_utilization_percent: Option<f64>,
    least_busy_worker_utilization_percent: Option<f64>,
    utilizations: &[f64],
) -> Vec<String> {
    let mut observations = Vec::new();
    if window_ns == 0 {
        observations.push(
            "all snapshots share one timestamp, so worker utilization was not computed".to_owned(),
        );
    }
    if last.num_alive_tasks > first.num_alive_tasks {
        observations.push(format!(
            "live task count rose from {} to {} (peak {peak_alive_tasks})",
            first.num_alive_tasks, last.num_alive_tasks
        ));
    } else if last.num_alive_tasks < first.num_alive_tasks {
        observations.push(format!(
            "live task count fell from {} to {}",
            first.num_alive_tasks, last.num_alive_tasks
        ));
    }
    let (queue, unit) = if rayon_id(first.runtime_id.as_deref()) {
        ("external submission queue", "job(s)")
    } else {
        ("global queue", "task(s)")
    };
    if last.global_queue_depth > 0 {
        observations.push(format!(
            "{queue} still held {} {unit} in the final snapshot",
            last.global_queue_depth
        ));
    } else if peak_global_queue_depth > 0 {
        observations.push(format!(
            "{queue} peaked at {peak_global_queue_depth} {unit}"
        ));
    }
    if let (Some(busiest), Some(least)) = (
        busiest_worker_utilization_percent,
        least_busy_worker_utilization_percent,
    ) && busiest >= 25.0
        && busiest >= 2.0 * least
    {
        observations.push(format!(
            "worker utilization is uneven: busiest {busiest:.1}% vs least busy {least:.1}%"
        ));
    }
    if utilizations.is_empty() && window_ns > 0 {
        observations.push(
            "no worker busy-time samples were available, so utilization was not computed"
                .to_owned(),
        );
    }
    observations
}

const fn delta_option(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    match (start, end) {
        (Some(start), Some(end)) => Some(end.saturating_sub(start)),
        _ => None,
    }
}

#[allow(clippy::cast_precision_loss)] // Utilization is a display ratio; the counters stay exact.
pub(super) fn ratio_percent(numerator: u64, denominator: u64) -> f64 {
    if denominator == 0 {
        return 0.0;
    }
    100.0 * (numerator as f64) / (denominator as f64)
}

#[allow(clippy::cast_precision_loss)] // The divisor is a small worker count; the mean is approximate.
fn average(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let sum: f64 = values.iter().sum();
    Some(sum / values.len() as f64)
}

fn format_percent(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.2}%"),
        None => "n/a".to_owned(),
    }
}

fn format_delta(value: Option<u64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "n/a".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_NS: u64 = 1_700_000_000_000_000_000;

    fn line(unix_ns: u64, alive: usize, queue: usize, workers: &str) -> String {
        format!(
            r#"{{"schema_version":1,"unix_ns":{unix_ns},"num_workers":2,"num_alive_tasks":{alive},"global_queue_depth":{queue},"workers":[{workers}]}}"#
        )
    }

    fn optional_u64_json(value: Option<u64>) -> String {
        match value {
            Some(value) => value.to_string(),
            None => "null".to_owned(),
        }
    }

    fn worker_json(
        worker: usize,
        busy_ns: Option<u64>,
        park_count: Option<u64>,
        park_unpark_count: Option<u64>,
    ) -> String {
        let busy_ns = optional_u64_json(busy_ns);
        let park_count = optional_u64_json(park_count);
        let park_unpark_count = optional_u64_json(park_unpark_count);
        format!(
            r#"{{"worker":{worker},"total_busy_ns":{busy_ns},"park_count":{park_count},"park_unpark_count":{park_unpark_count}}}"#
        )
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn parses_snapshots_and_applies_defaults() {
        let input = format!(
            "{}\n\n{}\n",
            line(BASE_NS, 4, 0, ""),
            r#"{"schema_version":1,"unix_ns":1700000000000000001,"num_workers":1,"num_alive_tasks":5,"global_queue_depth":2}"#
        );
        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].schema_version, 1);
        assert_eq!(snapshots[0].unix_ns, u128::from(BASE_NS));
        assert_eq!(snapshots[0].workers, [] as [WorkerMetricsSnapshot; 0]);
        assert_eq!(snapshots[1].workers.len(), 0);
        assert_eq!(snapshots[1].num_workers, 1);
        assert_eq!(snapshots[1].global_queue_depth, 2);
    }

    #[test]
    fn parses_workers_with_omitted_optional_fields() {
        let input = r#"{"schema_version":1,"unix_ns":1,"num_workers":1,"num_alive_tasks":0,"global_queue_depth":0,"workers":[{"worker":0}]}"#;
        let snapshots = parse_runtime_metrics_jsonl(input).unwrap();
        let worker = &snapshots[0].workers[0];
        assert_eq!(worker.worker, 0);
        assert_eq!(worker.total_busy_ns, None);
        assert_eq!(worker.park_count, None);
        assert_eq!(worker.park_unpark_count, None);
    }

    #[test]
    fn tolerates_a_truncated_trailing_line() {
        let complete = line(BASE_NS, 3, 1, &worker_json(0, Some(10), Some(1), Some(2)));
        let input = format!("{complete}\n{}", r#"{"schema_version":1,"unix_ns":170000"#);
        let (snapshots, truncated) = parse_runtime_metrics_jsonl_with_status(&input).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert!(truncated);

        let summary = summarize_runtime_metrics_snapshots(&snapshots, truncated).unwrap();
        assert!(summary.truncated_tail_dropped);
        assert!(
            summary
                .observations
                .iter()
                .any(|observation| observation.contains("truncated"))
        );
    }

    #[test]
    fn rejects_a_malformed_non_final_line() {
        let input = format!("not-json\n{}\n", line(BASE_NS, 1, 0, ""));
        let error = parse_runtime_metrics_jsonl(&input).unwrap_err();
        assert!(error.contains("line 1"));
        assert!(error.contains("invalid runtime metrics JSON"));
    }

    #[test]
    fn rejects_a_malformed_final_line_that_is_newline_terminated() {
        let input = format!("{}\nnot-json\n", line(BASE_NS, 1, 0, ""));
        let error = parse_runtime_metrics_jsonl(&input).unwrap_err();
        assert!(error.contains("line 2"));
    }

    #[test]
    fn rejects_an_unsupported_schema_version() {
        let input = r#"{"schema_version":2,"unix_ns":1,"num_workers":1,"num_alive_tasks":0,"global_queue_depth":0}"#;
        let error = parse_runtime_metrics_jsonl(input).unwrap_err();
        assert!(error.contains("unsupported runtime metrics schema_version 2"));
    }

    #[test]
    fn rejects_empty_input() {
        let error = parse_runtime_metrics_jsonl("").unwrap_err();
        assert!(error.contains("no snapshots"));
        let error = parse_runtime_metrics_jsonl("\n  \n\t\n").unwrap_err();
        assert!(error.contains("no snapshots"));
    }

    #[test]
    fn summarizes_a_single_snapshot() {
        let input = line(BASE_NS, 7, 2, &worker_json(0, Some(500), Some(3), Some(4)));
        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();
        assert_eq!(summary.snapshot_count, 1);
        assert!(!summary.truncated_tail_dropped);
        assert_eq!(summary.window_ns, 0);
        assert_eq!(summary.num_workers, 2);
        assert_eq!(summary.first_alive_tasks, 7);
        assert_eq!(summary.last_alive_tasks, 7);
        assert_eq!(summary.peak_alive_tasks, 7);
        assert_eq!(summary.first_global_queue_depth, 2);
        assert_eq!(summary.last_global_queue_depth, 2);
        assert_eq!(summary.peak_global_queue_depth, 2);
        assert_eq!(summary.avg_worker_utilization_percent, None);
        assert_eq!(summary.busiest_worker_utilization_percent, None);
        assert_eq!(summary.least_busy_worker_utilization_percent, None);
        assert_eq!(summary.workers.len(), 1);
        assert_eq!(summary.workers[0].busy_ns_delta, 0);
        assert_eq!(summary.workers[0].utilization_percent, None);
        assert_eq!(summary.workers[0].park_delta, Some(0));
        assert_eq!(summary.workers[0].park_unpark_delta, Some(0));
        assert!(
            summary
                .observations
                .iter()
                .any(|observation| observation.contains("share one timestamp"))
        );
    }

    #[test]
    fn summarizes_worker_utilization_and_imbalance() {
        let first_workers = format!(
            "{},{}",
            worker_json(0, Some(100), Some(1), Some(2)),
            worker_json(1, Some(1_000), Some(4), Some(5))
        );
        let last_workers = format!(
            "{},{}",
            worker_json(0, Some(400), Some(3), Some(4)),
            worker_json(1, Some(1_100), Some(6), Some(7))
        );
        let input = format!(
            "{}\n{}\n",
            line(BASE_NS, 10, 0, &first_workers),
            line(BASE_NS + 1_000, 25, 4, &last_workers)
        );
        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();

        assert_eq!(summary.snapshot_count, 2);
        assert_eq!(summary.window_ns, 1_000);
        assert_eq!(summary.first_alive_tasks, 10);
        assert_eq!(summary.last_alive_tasks, 25);
        assert_eq!(summary.peak_alive_tasks, 25);
        assert_eq!(summary.first_global_queue_depth, 0);
        assert_eq!(summary.last_global_queue_depth, 4);
        assert_eq!(summary.peak_global_queue_depth, 4);

        assert_eq!(summary.workers.len(), 2);
        assert_eq!(summary.workers[0].worker, 0);
        assert_eq!(summary.workers[0].busy_ns_delta, 300);
        assert_close(summary.workers[0].utilization_percent.unwrap(), 30.0);
        assert_eq!(summary.workers[0].park_delta, Some(2));
        assert_eq!(summary.workers[0].park_unpark_delta, Some(2));
        assert_eq!(summary.workers[1].worker, 1);
        assert_eq!(summary.workers[1].busy_ns_delta, 100);
        assert_close(summary.workers[1].utilization_percent.unwrap(), 10.0);

        assert_close(summary.avg_worker_utilization_percent.unwrap(), 20.0);
        assert_close(summary.busiest_worker_utilization_percent.unwrap(), 30.0);
        assert_close(summary.least_busy_worker_utilization_percent.unwrap(), 10.0);

        assert!(
            summary
                .observations
                .iter()
                .any(|observation| observation.contains("live task count rose"))
        );
        assert!(
            summary
                .observations
                .iter()
                .any(|observation| observation.contains("uneven"))
        );
        assert!(
            summary
                .observations
                .iter()
                .any(|observation| observation.contains("global queue still held"))
        );
    }

    #[test]
    fn summarizes_without_worker_busy_metrics() {
        let workers = worker_json(0, None, None, None);
        let input = format!(
            "{}\n{}\n",
            line(BASE_NS, 1, 0, &workers),
            line(BASE_NS + 5, 2, 0, &workers)
        );
        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();

        assert_eq!(summary.window_ns, 5);
        assert_eq!(summary.workers.len(), 1);
        assert_eq!(summary.workers[0].busy_ns_delta, 0);
        assert_eq!(summary.workers[0].utilization_percent, None);
        assert_eq!(summary.workers[0].park_delta, None);
        assert_eq!(summary.workers[0].park_unpark_delta, None);
        assert_eq!(summary.avg_worker_utilization_percent, None);
        assert_eq!(summary.busiest_worker_utilization_percent, None);
        assert_eq!(summary.least_busy_worker_utilization_percent, None);
        assert!(
            summary
                .observations
                .iter()
                .any(|observation| observation.contains("no worker busy-time samples"))
        );
    }

    #[test]
    fn rejects_summarizing_no_snapshots() {
        let error = summarize_runtime_metrics_snapshots(&[], false).unwrap_err();
        assert!(error.contains("empty runtime metrics log"));
    }

    #[test]
    fn renders_a_text_summary() {
        let first_workers = format!(
            "{},{}",
            worker_json(0, Some(100), Some(1), Some(2)),
            worker_json(1, Some(1_000), Some(4), Some(5))
        );
        let last_workers = format!(
            "{},{}",
            worker_json(0, Some(400), Some(3), Some(4)),
            worker_json(1, Some(1_100), Some(6), Some(7))
        );
        let input = format!(
            "{}\n{}\n",
            line(BASE_NS, 10, 0, &first_workers),
            line(BASE_NS + 1_000, 25, 4, &last_workers)
        );
        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();
        let text = render_runtime_metrics_text(&summary);

        assert_ne!(text, String::new());
        assert!(text.contains("runtime metrics snapshots: 2"));
        assert!(text.contains("window: 1000 ns"));
        assert!(text.contains("worker 0: busy +300 ns (30.00%)"));
        assert!(text.contains("observations:"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn renders_unavailable_worker_utilization_without_percent_sign() {
        let input = line(BASE_NS, 7, 2, &worker_json(0, Some(500), Some(3), Some(4)));
        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();

        let json = serde_json::to_value(&summary).unwrap();
        assert!(json["workers"][0]["utilization_percent"].is_null());

        let text = render_runtime_metrics_text(&summary);
        assert!(text.contains("worker 0: busy +0 ns (unavailable)"));
    }

    #[test]
    fn summarizes_multiple_runtimes_without_worker_index_collisions() {
        let input = [
            // Control runtime (id 1, 1 worker) — nearly idle
            format!(
                r#"{{"schema_version":1,"unix_ns":{BASE_NS},"runtime_id":"1","runtime_name":"control","num_workers":1,"num_alive_tasks":1,"global_queue_depth":0,"workers":[{}]}}"#,
                worker_json(0, Some(0), Some(1), Some(1))
            ),
            // Worker 0 (id 2, 1 worker) — busy
            format!(
                r#"{{"schema_version":1,"unix_ns":{BASE_NS},"runtime_id":"2","runtime_name":"worker-0","num_workers":1,"num_alive_tasks":4,"global_queue_depth":1,"workers":[{}]}}"#,
                worker_json(0, Some(100), Some(2), Some(3))
            ),
            // Disk IO runtime (id 10, 2 workers) — ensures numeric id ordering (1, 2, 10)
            format!(
                r#"{{"schema_version":1,"unix_ns":{BASE_NS},"runtime_id":"10","runtime_name":"disk-io","num_workers":2,"num_alive_tasks":2,"global_queue_depth":0,"workers":[{},{}]}}"#,
                worker_json(0, Some(50), Some(1), Some(1)),
                worker_json(1, Some(50), Some(1), Some(1))
            ),
            format!(
                r#"{{"schema_version":1,"unix_ns":{},"runtime_id":"1","runtime_name":"control","num_workers":1,"num_alive_tasks":1,"global_queue_depth":0,"workers":[{}]}}"#,
                BASE_NS + 1_000,
                worker_json(0, Some(50), Some(2), Some(2))
            ),
            format!(
                r#"{{"schema_version":1,"unix_ns":{},"runtime_id":"2","runtime_name":"worker-0","num_workers":1,"num_alive_tasks":6,"global_queue_depth":3,"workers":[{}]}}"#,
                BASE_NS + 1_000,
                worker_json(0, Some(900), Some(10), Some(12))
            ),
            format!(
                r#"{{"schema_version":1,"unix_ns":{},"runtime_id":"10","runtime_name":"disk-io","num_workers":2,"num_alive_tasks":3,"global_queue_depth":0,"workers":[{},{}]}}"#,
                BASE_NS + 1_000,
                worker_json(0, Some(250), Some(5), Some(5)),
                worker_json(1, Some(150), Some(4), Some(4))
            ),
        ]
        .join("\n");

        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();

        assert_eq!(summary.snapshot_count, 6);
        assert_eq!(summary.window_ns, 1_000);
        assert_eq!(summary.num_workers, 4);
        assert_eq!(summary.first_alive_tasks, 7);
        assert_eq!(summary.last_alive_tasks, 10);
        assert_eq!(summary.peak_alive_tasks, 10);
        assert_eq!(summary.first_global_queue_depth, 1);
        assert_eq!(summary.last_global_queue_depth, 3);
        assert_eq!(summary.peak_global_queue_depth, 3);
        // Top-level workers stay empty so worker 0 from distinct runtimes never collides.
        assert_eq!(summary.workers, [] as [WorkerUtilizationSummary; 0]);
        assert_eq!(summary.runtimes.len(), 3);

        let control = &summary.runtimes[0];
        assert_eq!(control.runtime_id.as_deref(), Some("1"));
        assert_eq!(control.runtime_name.as_deref(), Some("control"));
        assert_eq!(control.workers[0].busy_ns_delta, 50);
        assert_close(control.workers[0].utilization_percent.unwrap(), 5.0);

        let w0 = &summary.runtimes[1];
        assert_eq!(w0.runtime_id.as_deref(), Some("2"));
        assert_eq!(w0.runtime_name.as_deref(), Some("worker-0"));
        assert_eq!(w0.workers[0].busy_ns_delta, 800);
        assert_close(w0.workers[0].utilization_percent.unwrap(), 80.0);

        let disk_io = &summary.runtimes[2];
        assert_eq!(disk_io.runtime_id.as_deref(), Some("10"));
        assert_eq!(disk_io.runtime_name.as_deref(), Some("disk-io"));
        assert_eq!(disk_io.workers.len(), 2);
        assert_close(disk_io.workers[0].utilization_percent.unwrap(), 20.0);
        assert_close(disk_io.workers[1].utilization_percent.unwrap(), 10.0);

        assert_close(summary.busiest_worker_utilization_percent.unwrap(), 80.0);
        assert_close(summary.least_busy_worker_utilization_percent.unwrap(), 5.0);
        assert_close(summary.avg_worker_utilization_percent.unwrap(), 28.75);
        assert!(
            summary
                .observations
                .iter()
                .any(|o| o.contains("observed 3 Tokio runtimes (4 total workers)"))
        );
        assert!(
            summary
                .observations
                .iter()
                .any(|o| o.contains("uneven across runtimes"))
        );

        let text = render_runtime_metrics_text(&summary);
        assert!(text.contains("runtimes: 3"));
        assert!(text.contains("runtime control (id 1):"));
        assert!(text.contains("runtime worker-0 (id 2):"));
        assert!(text.contains("    - global queue still held 3 task(s) in the final snapshot"));
        assert!(text.contains("runtime disk-io (id 10):"));
    }

    #[test]
    fn single_tagged_runtime_keeps_top_level_fields_and_records_identity() {
        let input = [
            format!(
                r#"{{"schema_version":1,"unix_ns":{BASE_NS},"runtime_id":"5","num_workers":1,"num_alive_tasks":1,"global_queue_depth":0,"workers":[{}]}}"#,
                worker_json(0, Some(100), Some(1), Some(2))
            ),
            format!(
                r#"{{"schema_version":1,"unix_ns":{},"runtime_id":"5","runtime_name":"main","num_workers":1,"num_alive_tasks":2,"global_queue_depth":0,"workers":[{}]}}"#,
                BASE_NS + 1_000,
                worker_json(0, Some(300), Some(2), Some(3))
            ),
        ]
        .join("\n");

        let snapshots = parse_runtime_metrics_jsonl(&input).unwrap();
        let summary = summarize_runtime_metrics_snapshots(&snapshots, false).unwrap();

        assert_eq!(summary.workers.len(), 1);
        assert_eq!(summary.workers[0].busy_ns_delta, 200);
        assert_eq!(summary.runtimes.len(), 1);
        assert_eq!(summary.runtimes[0].runtime_id.as_deref(), Some("5"));
        assert_eq!(summary.runtimes[0].runtime_name.as_deref(), Some("main"));

        let text = render_runtime_metrics_text(&summary);
        assert!(text.contains("runtime main (id 5)"));
    }

    #[test]
    fn legacy_untagged_summary_omits_runtimes_array_and_separates_mixed_logs() {
        let legacy = line(BASE_NS, 2, 0, &worker_json(0, Some(10), Some(1), Some(2)));
        let legacy_summary = summarize_runtime_metrics_snapshots(
            &parse_runtime_metrics_jsonl(&legacy).unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(legacy_summary.runtimes, [] as [PerRuntimeMetricsSummary; 0]);
        let json = serde_json::to_value(&legacy_summary).unwrap();
        assert!(json.get("runtimes").is_none());

        let tagged = format!(
            r#"{{"schema_version":1,"unix_ns":{BASE_NS},"runtime_id":"3","runtime_name":"rt\u001b[31m","num_workers":1,"num_alive_tasks":1,"global_queue_depth":0,"workers":[{}]}}"#,
            worker_json(0, Some(20), Some(1), Some(1))
        );
        let mixed = format!("{legacy}\n{tagged}\n");
        let summary = summarize_runtime_metrics_snapshots(
            &parse_runtime_metrics_jsonl(&mixed).unwrap(),
            false,
        )
        .unwrap();
        assert_eq!(summary.runtimes.len(), 2);
        assert_eq!(summary.runtimes[0].runtime_id, None);
        assert_eq!(summary.runtimes[1].runtime_id.as_deref(), Some("3"));

        let text = render_runtime_metrics_text(&summary);
        assert!(text.contains("runtime (untagged):"));
        assert!(!text.contains('\u{1b}'));
    }
}
