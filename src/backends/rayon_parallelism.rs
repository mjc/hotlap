//! Evidence-based concurrency, serial-tail, and mixed Tokio/Rayon pressure diagnostics.
//!
//! Uses a bounded raw interval sweep from [`super::task_stitch::sweep_stitch_log_path`] for wall
//! union, idle gaps, cross-worker overlap, same-worker nesting, and serial tail. Never divides
//! cumulative busy time by an unrelated runtime-metrics window, and keeps Tokio and Rayon
//! capacity/queue evidence separated.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

use super::rayon_events::RayonSummary;
use super::runtime_metrics::RuntimeMetricsSummary;
use super::task_stitch::{self, IntervalSweep, StitchLogSummary};
use crate::folded::printable_field;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TimelineScope {
    Rayon,
    Tokio,
    Mixed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct Parallelism {
    pub timeline_scope: TimelineScope,
    pub mixed_activity: Option<task_stitch::MixedActivity>,
    pub mixed_workers_exceeded_cpus: Option<bool>,
    pub observed_busy_ns: u128,
    pub wall_window_ns: Option<u64>,
    pub wall_union_ns: Option<u128>,
    pub idle_ns: Option<u128>,
    pub idle_windows: Option<usize>,
    pub overlap_ns: Option<u128>,
    pub same_worker_overlap_intervals: Option<usize>,
    pub same_worker_overlap_ns: Option<u128>,
    pub peak_concurrency: Option<usize>,
    pub peak_interval_depth: Option<usize>,
    pub serial_tail_ns: Option<u128>,
    pub average_concurrency: Option<f64>,
    pub active_concurrency: Option<f64>,
    pub parallel_efficiency: Option<f64>,
    pub observed_workers: Option<usize>,
    #[serde(flatten)]
    capacity: WorkerEvidence,
    pub scheduling_pressure: SchedulingPressure,
    pub evidence: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SchedulingPressure {
    Confirmed,
    Possible,
    NotObserved,
    Unknown,
}

impl Parallelism {
    pub(super) fn text(&self) -> String {
        let mut out = String::from("Parallelism and runtime pressure\n");
        let _ = writeln!(
            out,
            "timeline_scope={:?} observed_busy_ns={} wall_window_ns={} wall_union_ns={} idle_ns={} idle_windows={} overlap_ns={} serial_tail_ns={}",
            self.timeline_scope,
            self.observed_busy_ns,
            opt_display(self.wall_window_ns),
            opt_display(self.wall_union_ns),
            opt_display(self.idle_ns),
            opt_display(self.idle_windows),
            opt_display(self.overlap_ns),
            opt_display(self.serial_tail_ns),
        );
        if let Some(a) = self.mixed_activity {
            let _ = writeln!(
                out,
                "Tokio active {} ns, Rayon active {} ns, concurrent on distinct threads {} ns in {} windows, peak {} workers, exceeded available CPUs {}",
                a.tokio_active_ns,
                a.rayon_active_ns,
                a.concurrent_ns,
                a.concurrent_windows,
                a.peak_concurrent_workers,
                opt_display(self.mixed_workers_exceeded_cpus)
            );
            if let Some([start, end]) = a.peak_window_unix_ns {
                let _ = writeln!(out, "Peak mixed interval {start}..{end} Unix ns");
            }
        }
        if let Some(concurrency) = self.average_concurrency {
            let _ = writeln!(out, "average_concurrency={concurrency:.2}");
        }
        if let Some(active) = self.active_concurrency {
            let _ = writeln!(out, "active_concurrency={active:.2}");
        }
        if let Some(efficiency) = self.parallel_efficiency {
            let _ = writeln!(out, "parallel_efficiency={efficiency:.3}");
        }
        if let Some(peak) = self.peak_concurrency {
            let depth = self
                .peak_interval_depth
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
            let _ = writeln!(out, "peak_concurrency={peak} peak_interval_depth={depth}");
        }
        if let Some(nested) = self.same_worker_overlap_intervals
            && nested > 0
        {
            let _ = writeln!(
                out,
                "same_worker_overlap_intervals={nested} same_worker_overlap_ns={}",
                opt_display(self.same_worker_overlap_ns),
            );
        }
        let _ = writeln!(
            out,
            "observed_workers={} worker_capacity={} rayon_worker_capacity={} runtime_workers={} available_cpus={} rayon_cpu_ns={}",
            opt_display(self.observed_workers),
            opt_display(self.capacity.worker_capacity),
            opt_display(self.capacity.rayon_worker_capacity),
            self.capacity.runtime_workers,
            opt_display(self.capacity.available_cpus),
            opt_display(self.capacity.rayon_cpu_ns),
        );
        let _ = writeln!(
            out,
            "peak_queue_depth={} rayon_pending_external_peak={} local_queue_observations={} queue_nonempty_observations={} runnable_delay_ns={} pressure={:?}",
            opt_display(self.capacity.peak_queue_depth),
            opt_display(self.capacity.rayon_pending_external_peak),
            self.capacity.local_queue_observations,
            self.capacity.queue_nonempty_observations,
            opt_display(self.capacity.runnable_delay_ns),
            self.scheduling_pressure,
        );
        for item in &self.evidence {
            let _ = writeln!(out, "- {}", printable_field(item));
        }
        out
    }
}

fn opt_display<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
}

fn sweep_scope(sweep: &IntervalSweep) -> TimelineScope {
    let has_tokio = sweep.has_instrumented_futures || sweep.has_runtime_hooks;
    match (sweep.has_rayon_jobs, has_tokio) {
        (true, false) => TimelineScope::Rayon,
        (true, true) => TimelineScope::Mixed,
        (false, true) => TimelineScope::Tokio,
        (false, false) => TimelineScope::Unknown,
    }
}

fn summary_scope(summary: &StitchLogSummary) -> TimelineScope {
    let has_tokio = summary.has_instrumented_futures || summary.has_runtime_hooks;
    match (summary.has_rayon_jobs, has_tokio) {
        (true, false) => TimelineScope::Rayon,
        (true, true) => TimelineScope::Mixed,
        (false, true) => TimelineScope::Tokio,
        (false, false) => TimelineScope::Unknown,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct WorkerEvidence {
    worker_capacity: Option<u64>,
    rayon_worker_capacity: Option<u64>,
    available_cpus: Option<u64>,
    runtime_workers: u64,
    rayon_cpu_ns: Option<u64>,
    peak_queue_depth: Option<u64>,
    rayon_pending_external_peak: Option<u64>,
    local_queue_observations: u64,
    queue_nonempty_observations: u64,
    runnable_delay_ns: Option<u64>,
}

fn capacity(
    rayon: Option<&RayonSummary>,
    metrics: Option<&RuntimeMetricsSummary>,
) -> WorkerEvidence {
    let mut rayon_pool_workers: BTreeMap<&str, u64> = BTreeMap::new();
    let mut available_cpus: Option<u64> = None;
    let mut local_queue_observations = 0_u64;
    let mut queue_nonempty_observations = 0_u64;
    let mut rayon_cpu_ns: Option<u64> = None;
    let mut runnable_delay_ns: Option<u64> = None;
    if let Some(summary) = rayon {
        for (pool_id, pool) in &summary.pools {
            if let Some(n) = pool.num_workers {
                rayon_pool_workers.insert(pool_id.as_str(), n);
            }
            if let Some(cpus) = pool.available_parallelism {
                available_cpus = Some(available_cpus.map_or(cpus, |old| old.min(cpus)));
            }
            local_queue_observations =
                local_queue_observations.saturating_add(pool.local_queue_observations);
            queue_nonempty_observations =
                queue_nonempty_observations.saturating_add(pool.local_queue_nonempty);
            for worker in pool.workers.values() {
                if let Some(cpu) = worker.cpu_ns {
                    rayon_cpu_ns = Some(rayon_cpu_ns.unwrap_or(0).saturating_add(cpu));
                }
                if let Some(delay) = worker.runnable_delay_ns {
                    runnable_delay_ns = Some(runnable_delay_ns.unwrap_or(0).saturating_add(delay));
                }
            }
        }
    }

    let mut runtime_workers = 0_u64;
    let mut peak_queue_depth: Option<u64> = None;
    let mut rayon_pending_external_peak: Option<u64> = None;

    if let Some(summary) = metrics {
        if summary.runtimes.is_empty() {
            // Untagged legacy runtime_metrics snapshots represent a single Tokio runtime.
            runtime_workers = summary.num_workers as u64;
            peak_queue_depth = Some(summary.peak_global_queue_depth as u64);
        } else {
            for runtime in &summary.runtimes {
                if runtime.is_rayon() {
                    if let Some(id) = runtime.runtime_id.as_deref() {
                        rayon_pool_workers
                            .entry(id)
                            .or_insert(runtime.num_workers as u64);
                    }
                    rayon_pending_external_peak = Some(
                        rayon_pending_external_peak
                            .unwrap_or(0)
                            .max(runtime.peak_global_queue_depth as u64),
                    );
                } else {
                    runtime_workers = runtime_workers.saturating_add(runtime.num_workers as u64);
                    peak_queue_depth = Some(
                        peak_queue_depth
                            .unwrap_or(0)
                            .max(runtime.peak_global_queue_depth as u64),
                    );
                }
            }
        }
    }

    let rayon_worker_capacity = (!rayon_pool_workers.is_empty()).then(|| {
        rayon_pool_workers
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add)
    });
    let combined_workers = rayon_worker_capacity
        .unwrap_or(0)
        .saturating_add(runtime_workers);
    let worker_capacity = (combined_workers > 0).then_some(combined_workers);

    WorkerEvidence {
        worker_capacity,
        rayon_worker_capacity,
        available_cpus,
        runtime_workers,
        rayon_cpu_ns,
        peak_queue_depth,
        rayon_pending_external_peak,
        local_queue_observations,
        queue_nonempty_observations,
        runnable_delay_ns,
    }
}

fn explain(
    evidence: &mut Vec<String>,
    sweep: Option<&IntervalSweep>,
    scope: TimelineScope,
    mixed_workers_exceeded_cpus: Option<bool>,
    metrics: Option<&RuntimeMetricsSummary>,
    rayon: Option<&RayonSummary>,
) {
    if let Some(a) = sweep.and_then(|s| s.mixed) {
        let message = if a.concurrent_ns == 0 {
            "No overlapping Tokio and Rayon work was observed on distinct threads."
        } else if mixed_workers_exceeded_cpus == Some(true) {
            "Overlapping job and poll intervals exceeded the available CPUs. Compare a smaller pool under the same workload."
        } else {
            "Tokio and Rayon work overlapped on distinct threads."
        };
        evidence.push(message.into());
    }
    if let Some(s) = sweep {
        if s.sweep_limit_hit {
            evidence.push(
                "Too many raw intervals for a bounded timeline. Try a shorter capture.".into(),
            );
        } else if s.has_summary_snapshot {
            evidence.push(
                "Summary snapshots lack interval endpoints. Use full recording for a timeline."
                    .into(),
            );
        }
        if s.truncated_tail_dropped
            || s.spawn_events != s.terminate_events
            || s.skipped_reversed_intervals > 0
        {
            evidence.push(
                "The capture is incomplete. Timeline values cover only recorded intervals.".into(),
            );
        }
        match scope {
            TimelineScope::Tokio => {
                evidence.push("Tokio intervals are excluded from Rayon capacity estimates.".into());
            }
            TimelineScope::Mixed if s.mixed.is_some() => evidence.push(
                "Intervals can include waits. Worker delay is cumulative and cannot identify which runtime caused it.".into(),
            ),
            TimelineScope::Mixed if s.has_summary_snapshot || s.sweep_limit_hit || s.truncated_tail_dropped || s.has_tracing_spans => evidence.push(
                "Cross-runtime overlap requires complete job and poll intervals without unclassified tracing spans.".into(),
            ),
            TimelineScope::Mixed => evidence.push(
                "Mixed intervals lack per-record runtime tags. The timeline covers both runtimes."
                    .into(),
            ),
            TimelineScope::Unknown => evidence.push("The trace has no runtime tags.".into()),
            TimelineScope::Rayon => (),
        }
    }
    if let Some(m) = metrics
        && rayon.is_some()
    {
        evidence.push(format!("Runtime metrics cover {} ns. Queue peaks are per pool. Worker delays and peaks may cover different windows.",m.window_ns));
    }
}

fn pressure(capacity: &WorkerEvidence, mixed_excess: Option<bool>) -> SchedulingPressure {
    let oversubscribed = capacity
        .available_cpus
        .is_some_and(|cpus| capacity.worker_capacity.unwrap_or_default() > cpus);
    let queued = capacity.peak_queue_depth.unwrap_or_default() > 0
        || capacity.rayon_pending_external_peak.unwrap_or_default() > 0
        || capacity.queue_nonempty_observations > 0;
    match capacity.runnable_delay_ns {
        Some(delay) if delay > 0 && (queued || mixed_excess == Some(true)) => {
            SchedulingPressure::Confirmed
        }
        Some(0) if !queued && capacity.local_queue_observations > 0 => {
            SchedulingPressure::NotObserved
        }
        _ if mixed_excess.unwrap_or(oversubscribed)
            || queued
            || capacity.runnable_delay_ns.is_some_and(|n| n > 0) =>
        {
            SchedulingPressure::Possible
        }
        _ => SchedulingPressure::Unknown,
    }
}

fn read_sweep(stitch_path: &Path, evidence: &mut Vec<String>) -> Option<IntervalSweep> {
    if stitch_path.is_file() {
        match task_stitch::sweep_stitch_log_path(stitch_path) {
            Ok(sweep) => Some(sweep),
            Err(err) => {
                evidence.push(format!(
                    "failed to sweep stitch intervals from {}: {err}",
                    stitch_path.display()
                ));
                None
            }
        }
    } else {
        None
    }
}

/// Combines a bounded raw HSTL interval sweep with typed Rayon and Tokio runtime summaries.
///
/// Interval-based timeline fields (`wall_window_ns`, `wall_union_ns`, `idle_ns`, `overlap_ns`,
/// `serial_tail_ns`, `average_concurrency`, `active_concurrency`, `parallel_efficiency`) are
/// populated only when `stitch_path` yields a complete bounded sweep. Summary-only logs, missing
/// files, and traces exceeding the sweep cap leave timeline fields as `None` instead of dividing
/// busy time by an unrelated runtime-metrics window.
pub(super) fn analyze(
    stitch: Option<&StitchLogSummary>,
    metrics: Option<&RuntimeMetricsSummary>,
    rayon: Option<&RayonSummary>,
    stitch_path: &Path,
) -> Option<Parallelism> {
    let mut evidence = Vec::new();
    let sweep = read_sweep(stitch_path, &mut evidence);
    if stitch.is_none() && metrics.is_none() && rayon.is_none() && sweep.is_none() {
        return None;
    }

    let timeline_scope = sweep
        .as_ref()
        .map(sweep_scope)
        .or_else(|| stitch.map(summary_scope))
        .unwrap_or(TimelineScope::Unknown);

    let capacity = capacity(rayon, metrics);

    let observed_busy_ns = sweep
        .as_ref()
        .filter(|s| !s.has_summary_snapshot)
        .map(|s| s.interval_busy_ns)
        .or_else(|| stitch.map(|s| s.overall.total_busy_ns))
        .unwrap_or(0);

    let complete_sweep = sweep.as_ref().filter(|s| {
        !s.sweep_limit_hit
            && s.interval_count > 0
            && !s.has_summary_snapshot
            && s.max_end_ns >= s.min_start_ns
    });
    let span_ns = complete_sweep.map(|s| s.max_end_ns.saturating_sub(s.min_start_ns));
    let wall_window_ns = span_ns
        .filter(|&ns| ns > 0)
        .and_then(|ns| u64::try_from(ns).ok());
    let wall_union_ns = complete_sweep.map(|s| s.wall_union_ns);
    let idle_ns = complete_sweep.map(|s| s.idle_ns);
    let idle_windows = complete_sweep.map(|s| s.idle_windows);
    let overlap_ns = complete_sweep.map(|s| s.overlap_ns);
    let same_worker_overlap_intervals = complete_sweep.map(|s| s.same_worker_overlap_intervals);
    let same_worker_overlap_ns = complete_sweep.map(|s| s.same_worker_overlap_ns);
    let peak_concurrency = complete_sweep.map(|s| s.peak_concurrency);
    let peak_interval_depth = complete_sweep.map(|s| s.peak_interval_depth);
    let serial_tail_ns = complete_sweep.map(|s| s.serial_tail_ns);
    let observed_workers = complete_sweep.map(|s| s.distinct_workers);
    #[allow(clippy::cast_precision_loss)]
    let average_concurrency = complete_sweep.and_then(|s| {
        let span = s.max_end_ns.saturating_sub(s.min_start_ns);
        (span > 0).then(|| s.weighted_concurrency_ns as f64 / span as f64)
    });
    #[allow(clippy::cast_precision_loss)]
    let active_concurrency = complete_sweep.and_then(|s| {
        (s.wall_union_ns > 0).then(|| s.weighted_concurrency_ns as f64 / s.wall_union_ns as f64)
    });
    let efficiency_capacity = match timeline_scope {
        TimelineScope::Rayon => capacity.rayon_worker_capacity,
        TimelineScope::Tokio => (capacity.runtime_workers > 0).then_some(capacity.runtime_workers),
        TimelineScope::Mixed => capacity.worker_capacity,
        TimelineScope::Unknown => None,
    };
    #[allow(clippy::cast_precision_loss)]
    let parallel_efficiency = match (average_concurrency, efficiency_capacity) {
        (Some(conc), Some(cap)) if cap > 0 => Some(conc / cap as f64),
        _ => None,
    };

    let mixed_activity = complete_sweep.and_then(|s| s.mixed);
    let mixed_workers_exceeded_cpus = mixed_activity
        .zip(capacity.available_cpus)
        .map(|(a, cpus)| a.peak_concurrent_workers as u64 > cpus);
    let scheduling_pressure = pressure(&capacity, mixed_workers_exceeded_cpus);
    explain(
        &mut evidence,
        sweep.as_ref(),
        timeline_scope,
        mixed_workers_exceeded_cpus,
        metrics,
        rayon,
    );
    Some(Parallelism {
        timeline_scope,
        mixed_activity,
        mixed_workers_exceeded_cpus,
        observed_busy_ns,
        wall_window_ns,
        wall_union_ns,
        idle_ns,
        idle_windows,
        overlap_ns,
        same_worker_overlap_intervals,
        same_worker_overlap_ns,
        peak_concurrency,
        peak_interval_depth,
        serial_tail_ns,
        average_concurrency,
        active_concurrency,
        parallel_efficiency,
        observed_workers,
        capacity,
        scheduling_pressure,
        evidence,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::backends::rayon_events::{Pool, Worker};
    use crate::backends::runtime_metrics::{PerRuntimeMetricsSummary, WorkerUtilizationSummary};
    use crate::backends::task_stitch::{DEFAULT_LONG_POLL_THRESHOLDS_NS, analyze_stitch_log_path};

    fn missing_path() -> &'static Path {
        Path::new("/nonexistent/hotlap-parallelism-test.hstl")
    }

    fn write_temp_hstl(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        file.flush().unwrap();
        file
    }

    fn build_hstl_v2(flags: u8, intervals: &[(u64, u64, u32)], spawns: usize) -> Vec<u8> {
        let base = 1_700_000_000_000_000_000_u128;
        let mut out = vec![0_u8; 32];
        out[0..4].copy_from_slice(b"HSTL");
        out[4] = 2;
        out[5] = flags;
        out[8..24].copy_from_slice(&base.to_le_bytes());
        out[24..28].copy_from_slice(&1_u32.to_le_bytes());
        out[28..32].copy_from_slice(&1_u32.to_le_bytes());
        let label = b"work";
        out.push(1);
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&(u16::try_from(label.len()).unwrap()).to_le_bytes());
        out.extend_from_slice(label);
        let mut tids: Vec<u64> = Vec::new();
        for &(tid, _, _) in intervals {
            if !tids.contains(&tid) {
                let idx = u16::try_from(tids.len()).unwrap();
                tids.push(tid);
                out.push(5);
                out.extend_from_slice(&idx.to_le_bytes());
                out.extend_from_slice(&tid.to_le_bytes());
            }
        }
        for i in 0..spawns {
            out.push(4);
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&tids.first().copied().unwrap_or(1).to_le_bytes());
            out.extend_from_slice(&(i as u64).to_le_bytes());
            out.extend_from_slice(&base.to_le_bytes());
        }
        for (i, &(tid, start, dur)) in intervals.iter().enumerate() {
            let tid_idx = u16::try_from(tids.iter().position(|&t| t == tid).unwrap()).unwrap();
            out.push(2);
            out.push(0);
            out.extend_from_slice(&tid_idx.to_le_bytes());
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&dur.to_le_bytes());
            out.extend_from_slice(&u32::try_from(i).unwrap().to_le_bytes());
            out.extend_from_slice(&start.to_le_bytes());
        }
        out
    }

    fn runtime_metrics(window_ns: u64, workers: usize, queue: usize) -> RuntimeMetricsSummary {
        RuntimeMetricsSummary {
            snapshot_count: 2,
            truncated_tail_dropped: false,
            window_ns,
            num_workers: workers,
            first_alive_tasks: 0,
            last_alive_tasks: 0,
            peak_alive_tasks: 0,
            first_global_queue_depth: 0,
            last_global_queue_depth: 0,
            peak_global_queue_depth: queue,
            avg_worker_utilization_percent: None,
            busiest_worker_utilization_percent: None,
            least_busy_worker_utilization_percent: None,
            workers: Vec::<WorkerUtilizationSummary>::new(),
            runtimes: Vec::new(),
            observations: Vec::new(),
        }
    }

    fn per_runtime(
        id: &str,
        workers: usize,
        queue: usize,
        alive: usize,
    ) -> PerRuntimeMetricsSummary {
        PerRuntimeMetricsSummary {
            runtime_id: Some(id.to_owned()),
            runtime_name: None,
            snapshot_count: 2,
            window_ns: 1_000,
            num_workers: workers,
            first_alive_tasks: alive,
            last_alive_tasks: alive,
            peak_alive_tasks: alive,
            first_global_queue_depth: queue,
            last_global_queue_depth: queue,
            peak_global_queue_depth: queue,
            avg_worker_utilization_percent: None,
            busiest_worker_utilization_percent: None,
            least_busy_worker_utilization_percent: None,
            workers: Vec::new(),
            observations: Vec::new(),
        }
    }

    fn rayon_summary(
        pool_id: &str,
        num_workers: Option<u64>,
        cpus: Option<u64>,
        queue_obs: u64,
        queue_nonempty: u64,
        cpu_ns: Option<u64>,
        delay_ns: Option<u64>,
    ) -> RayonSummary {
        let mut pool = Pool::default();
        pool.num_workers = num_workers;
        pool.available_parallelism = cpus;
        pool.local_queue_observations = queue_obs;
        pool.local_queue_nonempty = queue_nonempty;
        if cpu_ns.is_some() || delay_ns.is_some() {
            let mut worker = Worker::default();
            worker.cpu_ns = cpu_ns;
            worker.runnable_delay_ns = delay_ns;
            pool.workers.insert(10, worker);
        }
        let mut summary = RayonSummary::default();
        summary.pools.insert(pool_id.to_owned(), pool);
        summary
    }

    #[test]
    fn excess_workers_need_measured_delay_to_confirm_pressure() {
        let mut runtime = runtime_metrics(200, 2, 0);
        runtime.runtimes = vec![per_runtime("tokio:1", 2, 0, 0)];
        let mut pool = rayon_summary("rayon:1", Some(2), Some(1), 0, 0, None, None);
        let pending = capacity(Some(&pool), Some(&runtime));
        assert_eq!(pressure(&pending, Some(true)), SchedulingPressure::Possible);
        // More configured workers than CPUs, but never active together.
        assert_eq!(pressure(&pending, Some(false)), SchedulingPressure::Unknown);
        pool = rayon_summary("rayon:1", Some(2), Some(1), 0, 0, None, Some(12));
        let delayed = capacity(Some(&pool), Some(&runtime));
        assert_eq!(
            pressure(&delayed, Some(true)),
            SchedulingPressure::Confirmed
        );
        assert_eq!(
            pressure(&delayed, Some(false)),
            SchedulingPressure::Possible
        );
    }

    #[test]
    fn no_evidence_and_no_unrelated_metrics_window_fallback() {
        assert!(analyze(None, None, None, missing_path()).is_none());

        let metrics = runtime_metrics(2_000, 4, 0);
        let report = analyze(None, Some(&metrics), None, missing_path()).unwrap();
        assert_eq!(report.wall_window_ns, None);
        assert_eq!(report.average_concurrency, None);
        assert_eq!(report.capacity.worker_capacity, Some(4));
        assert_eq!(report.capacity.runtime_workers, 4);
        assert_eq!(report.scheduling_pressure, SchedulingPressure::Unknown);

        let mut summary = StitchLogSummary::default();
        summary.overall.count = 1;
        summary.overall.total_busy_ns = 1_000;
        let report = analyze(Some(&summary), Some(&metrics), None, missing_path()).unwrap();
        assert_eq!(report.average_concurrency, None);
        assert_eq!(report.wall_window_ns, None);
        assert_eq!(report.observed_busy_ns, 1_000);
    }

    #[test]
    fn rayon_sweep_reports_partial_balanced_nested_and_single_worker_timelines() {
        let rayon = rayon_summary("rayon:1", Some(2), Some(4), 2, 0, Some(30), Some(0));

        let partial = write_temp_hstl(&build_hstl_v2(
            1 << 3,
            &[(1, 0, 50), (2, 20, 30), (1, 70, 30)],
            1,
        ));
        let report = analyze(None, None, Some(&rayon), partial.path()).unwrap();
        assert_eq!(report.timeline_scope, TimelineScope::Rayon);
        assert_eq!(report.wall_window_ns, Some(100));
        assert_eq!(report.wall_union_ns, Some(80));
        assert_eq!(report.idle_ns, Some(20));
        assert_eq!(report.idle_windows, Some(1));
        assert_eq!(report.overlap_ns, Some(30));
        assert_eq!(report.peak_concurrency, Some(2));
        assert_eq!(report.serial_tail_ns, Some(30));
        assert!((report.average_concurrency.unwrap() - 1.1).abs() < 1e-9);
        assert!((report.active_concurrency.unwrap() - 1.375).abs() < 1e-9);
        assert!((report.parallel_efficiency.unwrap() - 0.55).abs() < 1e-9);
        assert_eq!(report.capacity.rayon_cpu_ns, Some(30));
        assert!(
            report
                .evidence
                .iter()
                .any(|item| item.contains("incomplete"))
        );

        let balanced = write_temp_hstl(&build_hstl_v2(1 << 3, &[(1, 0, 100), (2, 0, 100)], 0));
        let report = analyze(None, None, Some(&rayon), balanced.path()).unwrap();
        assert_eq!(report.serial_tail_ns, Some(0));
        assert_eq!(report.idle_ns, Some(0));
        assert_eq!(report.overlap_ns, Some(100));
        assert_eq!(report.parallel_efficiency, Some(1.0));

        let nested = write_temp_hstl(&build_hstl_v2(1 << 3, &[(1, 0, 100), (1, 20, 30)], 0));
        let report = analyze(None, None, Some(&rayon), nested.path()).unwrap();
        assert_eq!(report.observed_busy_ns, 130);
        assert_eq!(report.wall_union_ns, Some(100));
        assert_eq!(report.peak_concurrency, Some(1));
        assert_eq!(report.peak_interval_depth, Some(2));
        assert_eq!(report.same_worker_overlap_intervals, Some(1));
        assert_eq!(report.same_worker_overlap_ns, Some(30));
        assert_eq!(report.overlap_ns, Some(0));
        assert_eq!(report.average_concurrency, Some(1.0));
        assert_eq!(report.serial_tail_ns, Some(100));
    }

    #[test]
    fn mixed_evidence_excludes_tokio_from_rayon_and_distinguishes_pressure_states() {
        let mut metrics = runtime_metrics(5_000, 7, 7);
        metrics.runtimes = vec![
            per_runtime("tokio:1", 4, 2, 3),
            per_runtime("rayon:1", 3, 5, 1),
        ];
        let rayon = rayon_summary("rayon:1", Some(3), Some(4), 4, 2, Some(100), Some(200));
        let report = analyze(None, Some(&metrics), Some(&rayon), missing_path()).unwrap();
        assert_eq!(report.capacity.runtime_workers, 4);
        assert_eq!(report.capacity.peak_queue_depth, Some(2));
        assert_eq!(report.capacity.rayon_worker_capacity, Some(3));
        assert_eq!(report.capacity.rayon_pending_external_peak, Some(5));
        assert_eq!(report.capacity.worker_capacity, Some(7));
        assert_eq!(report.scheduling_pressure, SchedulingPressure::Confirmed);

        let possible_rayon = rayon_summary("rayon:1", Some(4), Some(4), 0, 0, None, None);
        let report = analyze(None, Some(&metrics), Some(&possible_rayon), missing_path()).unwrap();
        assert_eq!(report.scheduling_pressure, SchedulingPressure::Possible);

        let mut idle_metrics = runtime_metrics(5_000, 4, 0);
        idle_metrics.runtimes = vec![per_runtime("tokio:1", 4, 0, 0)];
        let idle_rayon = rayon_summary("rayon:1", Some(4), Some(4), 4, 0, Some(0), Some(0));
        let report = analyze(None, Some(&idle_metrics), Some(&idle_rayon), missing_path()).unwrap();
        assert_eq!(report.scheduling_pressure, SchedulingPressure::NotObserved);

        let seq_hstl = write_temp_hstl(&build_hstl_v2(1 << 3, &[(1, 0, 100)], 0));
        let seq_rayon = rayon_summary("rayon:1", Some(1), Some(4), 2, 0, Some(50), Some(0));
        let report = analyze(None, None, Some(&seq_rayon), seq_hstl.path()).unwrap();
        assert_eq!(report.scheduling_pressure, SchedulingPressure::NotObserved);
        assert_eq!(report.serial_tail_ns, Some(100));

        let missing_counters = rayon_summary("rayon:1", Some(2), None, 0, 0, None, None);
        let report = analyze(None, None, Some(&missing_counters), missing_path()).unwrap();
        assert_eq!(report.scheduling_pressure, SchedulingPressure::Unknown);

        // Tokio HSTL is excluded from Rayon efficiency and labeled accordingly.
        let tokio_hstl = write_temp_hstl(&build_hstl_v2(1 << 2, &[(1, 0, 100)], 0));
        let tokio_stitch =
            analyze_stitch_log_path(tokio_hstl.path(), &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let report = analyze(
            Some(&tokio_stitch),
            Some(&idle_metrics),
            Some(&seq_rayon),
            tokio_hstl.path(),
        )
        .unwrap();
        assert_eq!(report.timeline_scope, TimelineScope::Tokio);
        assert_eq!(report.parallel_efficiency, Some(0.25));
        assert!(
            report
                .evidence
                .iter()
                .any(|item| item.contains("excluded from Rayon"))
        );

        // Mixed HSTL flags combined Rayon + Tokio intervals.
        let mixed_hstl = write_temp_hstl(&build_hstl_v2((1 << 2) | (1 << 3), &[(1, 0, 100)], 0));
        let report = analyze(
            None,
            Some(&idle_metrics),
            Some(&seq_rayon),
            mixed_hstl.path(),
        )
        .unwrap();
        assert_eq!(report.timeline_scope, TimelineScope::Mixed);
        assert!(
            report
                .evidence
                .iter()
                .any(|item| item.contains("lack per-record runtime tags"))
        );
    }
}
