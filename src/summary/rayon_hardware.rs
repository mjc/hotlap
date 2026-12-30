//! Hardware and locality observations backed by per-sample CPU placement.
//!
//! CPU IDs and core IDs establish where samples ran, not NUMA-node locality,
//! cache behavior, memory bandwidth, or false sharing. Those require topology
//! and counter sources that current Linux perf and macOS CPU captures do not
//! retain.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Capture source for a recorded CPU placement.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CpuPlacementSource {
    /// `PERF_SAMPLE_CPU` plus `PERF_SAMPLE_TID` from a Linux perf sample.
    LinuxPerf,
    /// `core`, `thread/tid`, and `sample-time` from an xctrace CPU sample.
    MacosXctrace,
}

impl CpuPlacementSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxPerf => "linux perf",
            Self::MacosXctrace => "macOS xctrace",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RayonHardwareSummary {
    pub source: CpuPlacementSource,
    pub sampled_workers: usize,
    pub samples_with_cpu: u64,
    pub samples_without_time: u64,
    pub cpus: Vec<CpuSampleCount>,
    pub workers: Vec<WorkerCpuPlacement>,
    /// A sampled worker observed on multiple CPUs proves it ran on those CPUs
    /// during the capture. The number is a lower bound on intervening CPU
    /// changes, not an exact scheduler migration count.
    pub workers_observed_on_multiple_cpus: usize,
    pub observed_cpu_change_lower_bound: u64,
    pub unavailable: Vec<UnavailableHardwareMetric>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CpuSampleCount {
    pub cpu: u32,
    /// Number of captured Rayon samples assigned to this CPU. This is a sample
    /// count, not elapsed time or CPU utilization.
    pub samples: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkerCpuPlacement {
    pub pid: u32,
    pub tid: u64,
    pub samples: u64,
    pub distinct_cpus: Vec<u32>,
    /// `None` means sample timestamps were insufficient to establish an order.
    pub observed_cpu_change_lower_bound: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UnavailableHardwareMetric {
    pub metric: HardwareMetric,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareMetric {
    NumaLocality,
    CacheEffects,
    MemoryBandwidth,
    FalseSharing,
}

#[derive(Default)]
struct WorkerPlacement {
    samples: u64,
    cpus: BTreeSet<u32>,
    previous_time: Option<u64>,
    previous_cpu: Option<u32>,
    changes: Option<u64>,
}

/// Incremental placement collector for large trace exports. Memory is bounded
/// by distinct worker TIDs and observed CPUs rather than sample count.
#[derive(Default)]
pub(crate) struct RayonCpuPlacementAccumulator {
    cpu_counts: BTreeMap<u32, u64>,
    workers: BTreeMap<(u32, u64), WorkerPlacement>,
    samples_without_time: u64,
}

impl RayonCpuPlacementAccumulator {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record(&mut self, pid: u32, tid: u64, cpu: u32, time: Option<u64>) {
        *self.cpu_counts.entry(cpu).or_default() += 1;
        let worker = self
            .workers
            .entry((pid, tid))
            .or_insert_with(|| WorkerPlacement {
                changes: Some(0),
                ..WorkerPlacement::default()
            });
        worker.samples += 1;
        worker.cpus.insert(cpu);
        if let Some(time) = time {
            if let Some(previous_time) = worker.previous_time {
                if time > previous_time {
                    if worker.previous_cpu != Some(cpu) {
                        worker.changes = worker.changes.map(|count| count.saturating_add(1));
                    }
                } else {
                    worker.changes = None;
                }
            }
            worker.previous_time = Some(time);
            worker.previous_cpu = Some(cpu);
        } else {
            self.samples_without_time += 1;
            worker.changes = None;
            worker.previous_time = None;
            worker.previous_cpu = None;
        }
    }

    pub(crate) fn finish(self, source: CpuPlacementSource) -> RayonHardwareSummary {
        let mut workers_observed_on_multiple_cpus = 0;
        let mut observed_cpu_change_lower_bound = 0_u64;
        let workers = self
            .workers
            .into_iter()
            .map(|((pid, tid), worker)| {
                if worker.cpus.len() > 1 {
                    workers_observed_on_multiple_cpus += 1;
                }
                if let Some(changes) = worker.changes {
                    observed_cpu_change_lower_bound =
                        observed_cpu_change_lower_bound.saturating_add(changes);
                }
                WorkerCpuPlacement {
                    pid,
                    tid,
                    samples: worker.samples,
                    distinct_cpus: worker.cpus.into_iter().collect(),
                    observed_cpu_change_lower_bound: worker.changes,
                }
            })
            .collect::<Vec<_>>();
        build_summary(
            source,
            self.cpu_counts,
            workers,
            self.samples_without_time,
            observed_cpu_change_lower_bound,
            workers_observed_on_multiple_cpus,
        )
    }
}

fn build_summary(
    source: CpuPlacementSource,
    cpu_counts: BTreeMap<u32, u64>,
    workers: Vec<WorkerCpuPlacement>,
    samples_without_time: u64,
    observed_cpu_change_lower_bound: u64,
    workers_observed_on_multiple_cpus: usize,
) -> RayonHardwareSummary {
    RayonHardwareSummary {
        source,
        sampled_workers: workers.len(),
        samples_with_cpu: cpu_counts.values().copied().sum(),
        samples_without_time,
        cpus: cpu_counts
            .into_iter()
            .map(|(cpu, samples)| CpuSampleCount { cpu, samples })
            .collect(),
        workers,
        workers_observed_on_multiple_cpus,
        observed_cpu_change_lower_bound,
        unavailable: vec![
            UnavailableHardwareMetric {
                metric: HardwareMetric::NumaLocality,
                reason: "capture records CPU/core placement but no CPU-to-NUMA-node topology or memory-node access data".to_owned(),
            },
            UnavailableHardwareMetric {
                metric: HardwareMetric::CacheEffects,
                reason: "capture has no attributed cache PMU event counts".to_owned(),
            },
            UnavailableHardwareMetric {
                metric: HardwareMetric::MemoryBandwidth,
                reason: "capture has no memory-controller or uncore bandwidth counters".to_owned(),
            },
            UnavailableHardwareMetric {
                metric: HardwareMetric::FalseSharing,
                reason: "capture has no cache-line ownership or coherence evidence".to_owned(),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::{CpuPlacementSource, HardwareMetric, RayonCpuPlacementAccumulator};

    #[test]
    fn reports_changes_only_within_one_process_and_worker() {
        let mut samples = RayonCpuPlacementAccumulator::new();
        samples.record(1, 7, 2, Some(10));
        samples.record(1, 7, 5, Some(20));
        samples.record(2, 7, 2, Some(15));
        let summary = samples.finish(CpuPlacementSource::LinuxPerf);
        assert_eq!(summary.sampled_workers, 2);
        assert_eq!(summary.workers_observed_on_multiple_cpus, 1);
        assert_eq!(summary.observed_cpu_change_lower_bound, 1);
        assert_eq!(summary.workers[0].tid, 7);
        assert_eq!(summary.workers[0].observed_cpu_change_lower_bound, Some(1));
        assert_eq!(summary.cpus[0].samples, 2);
        assert!(
            summary
                .unavailable
                .iter()
                .any(|item| item.metric == HardwareMetric::FalseSharing)
        );
    }

    #[test]
    fn withholds_transition_claim_when_sample_order_is_unknown() {
        let mut samples = RayonCpuPlacementAccumulator::new();
        samples.record(1, 4, 1, Some(10));
        samples.record(1, 4, 3, None);
        let summary = samples.finish(CpuPlacementSource::MacosXctrace);
        assert_eq!(summary.workers_observed_on_multiple_cpus, 1);
        assert_eq!(summary.workers[0].observed_cpu_change_lower_bound, None);
        assert_eq!(summary.observed_cpu_change_lower_bound, 0);
        assert_eq!(summary.samples_without_time, 1);
    }

    #[test]
    fn empty_capture_has_no_observed_workers() {
        let summary = RayonCpuPlacementAccumulator::new().finish(CpuPlacementSource::LinuxPerf);
        assert_eq!(summary.samples_with_cpu, 0);
        assert_eq!(summary.workers.len(), 0);
        assert_eq!(summary.unavailable.len(), 4);
    }
}
