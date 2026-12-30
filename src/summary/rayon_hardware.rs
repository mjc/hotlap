//! Hardware and locality observations backed by per-sample CPU placement.
//!
//! CPU placement is kept separate from memory-access locality and hardware
//! counters: the latter require independent platform evidence.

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
    /// No native CPU-placement backend is available.
    Unsupported,
}

impl CpuPlacementSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxPerf => "linux perf",
            Self::MacosXctrace => "macOS xctrace",
            Self::Unsupported => "unsupported platform",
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
    #[serde(skip)]
    pub(crate) ordered_cpu_transitions: Vec<(u32, u64, u32, u32, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_locality: Option<NumaLocalitySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counters: Vec<HardwareCounterMeasurement>,
    pub unavailable: Vec<UnavailableHardwareMetric>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NumaLocalitySummary {
    pub topology_source: String,
    pub available_nodes: usize,
    pub is_uma: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_topology: Option<String>,
    pub nodes: Vec<NumaNodeSampleCount>,
    pub workers_observed_on_multiple_nodes: usize,
    pub observed_node_change_lower_bound: u64,
    pub attribution_limit: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NumaNodeSampleCount {
    pub node: u32,
    pub samples: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HardwareCounterMeasurement {
    pub metric: HardwareMetric,
    pub event: String,
    pub value: u64,
    pub unit: String,
    pub provenance: String,
    pub attribution: CounterAttribution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caveat: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CounterAttribution {
    PerRayonWorker,
    ProcessWide,
    SystemWide,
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
    Migrations,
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
    transitions: BTreeMap<(u32, u64), BTreeMap<(u32, u32), u64>>,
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
                    if let Some(prev_cpu) = worker.previous_cpu
                        && prev_cpu != cpu
                        && worker.changes.is_some()
                    {
                        worker.changes = worker.changes.map(|count| count.saturating_add(1));
                        let entry = self
                            .transitions
                            .entry((pid, tid))
                            .or_default()
                            .entry((prev_cpu, cpu))
                            .or_default();
                        *entry = entry.saturating_add(1);
                    }
                } else {
                    worker.changes = None;
                    self.transitions.remove(&(pid, tid));
                }
            }
            worker.previous_time = Some(time);
            worker.previous_cpu = Some(cpu);
        } else {
            self.samples_without_time += 1;
            worker.changes = None;
            worker.previous_time = None;
            worker.previous_cpu = None;
            self.transitions.remove(&(pid, tid));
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
        let transitions = self
            .transitions
            .into_iter()
            .flat_map(|((pid, tid), pairs)| {
                pairs
                    .into_iter()
                    .map(move |((from, to), count)| (pid, tid, from, to, count))
            })
            .collect();
        let mut summary = build_summary(
            source,
            self.cpu_counts,
            workers,
            self.samples_without_time,
            observed_cpu_change_lower_bound,
            workers_observed_on_multiple_cpus,
        );
        summary.numa_locality = None;
        summary.ordered_cpu_transitions = transitions;
        summary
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
        ordered_cpu_transitions: Vec::new(),
        numa_locality: None,
        counters: Vec::new(),
        unavailable: vec![
            UnavailableHardwareMetric { metric: HardwareMetric::Migrations, reason: "CPU placement changes are lower bounds; exact scheduler migration counters were not collected".to_owned() },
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

impl RayonHardwareSummary {
    /// Attach a measured counter without treating unrelated events as evidence
    /// for another metric.
    pub fn attach_counter(&mut self, counter: HardwareCounterMeasurement) {
        let metric = counter.metric;
        self.counters.push(counter);
        self.unavailable.retain(|entry| entry.metric != metric);
    }

    /// Record or replace the unavailability reason for a single metric so
    /// generic defaults are never duplicated alongside platform-specific causes.
    pub fn set_unavailable(&mut self, metric: HardwareMetric, reason: impl Into<String>) {
        self.unavailable.retain(|entry| entry.metric != metric);
        self.unavailable.push(UnavailableHardwareMetric {
            metric,
            reason: reason.into(),
        });
    }
}

/// Parse Linux node cpulists such as `0-5,12-17`.
///
/// # Errors
/// Returns a message for malformed CPU IDs, ranges or empty entries.
pub fn parse_cpu_list(input: &str) -> Result<BTreeSet<u32>, String> {
    let mut cpus = BTreeSet::new();
    for part in input.trim().split(',') {
        if part.is_empty() {
            return Err("empty CPU range".into());
        }
        let (start, end) = part.split_once('-').map_or((part, part), |(a, b)| (a, b));
        let start = start.parse::<u32>().map_err(|_| "invalid CPU number")?;
        let end = end.parse::<u32>().map_err(|_| "invalid CPU range end")?;
        if end < start || end - start > 1_000_000 {
            return Err("invalid CPU range".into());
        }
        cpus.extend(start..=end);
    }
    Ok(cpus)
}

/// Read topology from a caller supplied sysfs root for deterministic tests.
///
/// # Errors
/// Returns a message when sysfs cannot be read or has no populated nodes.
pub fn read_linux_numa_topology(
    root: &std::path::Path,
) -> Result<BTreeMap<u32, BTreeSet<u32>>, String> {
    let mut nodes = BTreeMap::new();
    for entry in std::fs::read_dir(root).map_err(|e| format!("cannot read NUMA topology: {e}"))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(number) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("node"))
            .and_then(|id| id.parse::<u32>().ok())
        else {
            continue;
        };
        let cpulist = std::fs::read_to_string(entry.path().join("cpulist")).map_err(|e| {
            format!(
                "cannot read {}: {e}",
                entry.path().join("cpulist").display()
            )
        })?;
        let cpus = parse_cpu_list(&cpulist)?;
        if !cpus.is_empty() {
            nodes.insert(number, cpus);
        }
    }
    if nodes.is_empty() {
        return Err("NUMA topology has no populated nodes".into());
    }
    Ok(nodes)
}

#[must_use]
pub fn map_numa_locality(
    summary: &RayonHardwareSummary,
    topology: &BTreeMap<u32, BTreeSet<u32>>,
    source: impl Into<String>,
    is_uma: bool,
) -> NumaLocalitySummary {
    let mut node_samples = BTreeMap::<u32, u64>::new();
    let cpu_node: BTreeMap<_, _> = topology
        .iter()
        .flat_map(|(node, cpus)| cpus.iter().map(move |cpu| (*cpu, *node)))
        .collect();
    for sample in &summary.cpus {
        if let Some(node) = cpu_node.get(&sample.cpu) {
            *node_samples.entry(*node).or_default() += sample.samples;
        }
    }
    let mut multiple = 0;
    for worker in &summary.workers {
        let nodes: BTreeSet<_> = worker
            .distinct_cpus
            .iter()
            .filter_map(|cpu| cpu_node.get(cpu))
            .collect();
        if nodes.len() > 1 {
            multiple += 1;
        }
    }
    let attribution_limit = "CPU execution-node residency does not establish memory-access node locality; memory-access counters are required".to_owned();
    let ordered_workers: BTreeSet<(u32, u64)> = summary
        .workers
        .iter()
        .filter(|worker| worker.observed_cpu_change_lower_bound.is_some())
        .map(|worker| (worker.pid, worker.tid))
        .collect();
    let node_change_lower_bound = summary
        .ordered_cpu_transitions
        .iter()
        .filter(|(pid, tid, from, to, _)| {
            ordered_workers.contains(&(*pid, *tid))
                && cpu_node
                    .get(from)
                    .zip(cpu_node.get(to))
                    .is_some_and(|(a, b)| a != b)
        })
        .fold(0_u64, |total, &(_, _, _, _, count)| {
            total.saturating_add(count)
        });
    NumaLocalitySummary {
        topology_source: source.into(),
        available_nodes: topology.len(),
        is_uma,
        core_topology: None,
        nodes: node_samples
            .into_iter()
            .map(|(node, samples)| NumaNodeSampleCount { node, samples })
            .collect(),
        workers_observed_on_multiple_nodes: multiple,
        observed_node_change_lower_bound: node_change_lower_bound,
        attribution_limit,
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
        assert_eq!(summary.unavailable.len(), 5);
    }

    #[test]
    fn parses_linux_cpu_lists_and_maps_cross_node_changes() {
        use super::{map_numa_locality, parse_cpu_list};
        use std::collections::{BTreeMap, BTreeSet};
        assert_eq!(
            parse_cpu_list("0-5,12-13,17").unwrap(),
            BTreeSet::from([0, 1, 2, 3, 4, 5, 12, 13, 17])
        );
        let mut samples = RayonCpuPlacementAccumulator::new();
        samples.record(1, 4, 1, Some(10));
        samples.record(1, 4, 8, Some(20));
        let summary = samples.finish(CpuPlacementSource::LinuxPerf);
        let topology = BTreeMap::from([(0, BTreeSet::from([1, 2])), (1, BTreeSet::from([8, 9]))]);
        let locality = map_numa_locality(&summary, &topology, "/sys/devices/system/node", false);
        assert_eq!(locality.nodes.len(), 2);
        assert_eq!(locality.workers_observed_on_multiple_nodes, 1);
        assert_eq!(locality.observed_node_change_lower_bound, 1);
        assert!(locality.attribution_limit.contains("memory-access"));
    }

    #[test]
    fn reads_sysfs_topology_and_reports_missing_root() {
        use super::read_linux_numa_topology;
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("node0")).unwrap();
        std::fs::write(temp.path().join("node0/cpulist"), "0-3,8\n").unwrap();
        assert_eq!(read_linux_numa_topology(temp.path()).unwrap()[&0].len(), 5);
        assert!(read_linux_numa_topology(&temp.path().join("missing")).is_err());
    }

    #[test]
    fn unordered_worker_samples_withhold_node_transition_bound() {
        use super::map_numa_locality;
        use std::collections::{BTreeMap, BTreeSet};
        let mut samples = RayonCpuPlacementAccumulator::new();
        samples.record(1, 4, 1, Some(20));
        samples.record(1, 4, 8, Some(10));
        let summary = samples.finish(CpuPlacementSource::LinuxPerf);
        let topology = BTreeMap::from([(0, BTreeSet::from([1])), (1, BTreeSet::from([8]))]);
        let locality = map_numa_locality(&summary, &topology, "fixture", false);
        assert_eq!(locality.workers_observed_on_multiple_nodes, 1);
        assert_eq!(locality.observed_node_change_lower_bound, 0);
    }
}
