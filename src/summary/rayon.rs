//! Automatic native Rayon detection and sampled work/imbalance summaries.
//!
//! Uses exact Rust crate-path matching (`rayon_core::` and `rayon::`, including
//! `<... as rayon_core::...>` and `<... as rayon::...>` impl paths) on
//! demangled folded stacks to avoid substring false positives.
//!
//! Sampled call stacks only estimate time distribution; exact steal, park,
//! wake, and queue-depth counts require runtime instrumentation (see
//! `hotlap-rayon` / HSTL).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::flamegraph::analysis::{count_as_f64, percentage, syscall_name};
use crate::folded::{deannotate, printable_field};
use crate::summary::threads::ThreadProfileSummary;

pub const RAYON_SUMMARY_SCHEMA_VERSION: u32 = 1;
pub(crate) type FoldedWorkerRows = BTreeMap<(u32, u32), BTreeMap<String, (u64, u64)>>;

const BASE_SAMPLED_CAVEAT: &str = "sampled call stacks estimate time distribution only; exact steal, park, wake, and queue-depth counts are not observable without instrumentation";
const THREAD_COMM_CAVEAT: &str = "worker balance uses sample counts from profile.threads matched by thread name. Shared names may include unrelated work. Event weights depend on sampling periods and can differ from CPU time.";
const NO_WORKER_ID_CAVEAT: &str =
    "worker balance requires distinct per-worker thread identities and Rayon worker frames";
const FOLDED_ROOT_CAVEAT: &str = "worker imbalance is grouped by folded root frame; threads sharing the same name cannot be separated without per-thread IDs";
const TRUNCATED_THREADS_CAVEAT: &str = "profile.threads reached the summary thread limit; additional worker threads may be omitted from imbalance calculations";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RayonProfileSummary {
    pub schema_version: u32,
    pub detected_via: RayonDetectionEvidence,
    /// Total weight across all parsed samples/stacks (in the profile's native unit).
    pub total_weight: u64,
    /// Weight of samples/stacks containing at least one `rayon_core::` or `rayon::` frame.
    pub rayon_weight: u64,
    pub rayon_percent: f64,
    /// Weight of samples/stacks with no recognized Rayon frame.
    pub non_rayon_weight: u64,
    pub non_rayon_percent: f64,
    /// Mutually exclusive leaf-work partition across `rayon_weight`.
    pub work: RayonWorkBreakdown,
    /// Sampled scheduler weight grouped by Rayon module (sums to `work.scheduler.weight`).
    pub scheduler_modules: Vec<RayonModuleEntry>,
    /// Per-worker imbalance metrics when distinct thread identities are available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_balance: Option<RayonWorkerBalance>,
    /// CPU/core placement observed in native per-sample capture data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware: Option<super::rayon_hardware::RayonHardwareSummary>,
    /// Honest scope caveats describing what sampled stacks cannot establish.
    pub caveats: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RayonDetectionEvidence {
    pub rayon_core_frames_seen: bool,
    pub rayon_iter_frames_seen: bool,
    pub matched_stacks: usize,
    pub total_stacks: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RayonWorkShare {
    pub weight: u64,
    pub percent_of_rayon: f64,
    pub percent_of_total: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RayonWorkBreakdown {
    pub scheduler: RayonWorkShare,
    pub iterators: RayonWorkShare,
    pub application: RayonWorkShare,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RayonModuleEntry {
    pub module: String,
    pub weight: u64,
    pub percent_of_scheduler: f64,
    pub percent_of_rayon: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RayonWorkerBasis {
    /// Exact per-sample identity from native samples or perf PID/TID metadata.
    SampledThreadIds,
    /// Thread totals from `profile.threads` filtered to `comm` values seen with Rayon stacks (e.g., Linux perf).
    ProfileThreadsByComm,
    /// Distinct thread-like root frames (frame 0) from folded stacks without thread metadata.
    FoldedRootFrames,
}

impl RayonWorkerBasis {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SampledThreadIds => "sampled_thread_ids",
            Self::ProfileThreadsByComm => "profile_threads_by_comm",
            Self::FoldedRootFrames => "folded_root_frames",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RayonWorkerEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u64>,
    pub name: String,
    pub weight: u64,
    pub percent_of_workers: f64,
    /// Sum of perf periods, kept separate from frequency-based sample counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_weight: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_weight: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterators_weight: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_weight: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RayonWorkerBalance {
    pub basis: RayonWorkerBasis,
    pub worker_count: usize,
    pub total_weight: u64,
    pub min_weight: u64,
    pub max_weight: u64,
    pub mean_weight: f64,
    /// `max_weight / min_weight` when `worker_count >= 2` and `min_weight > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_to_min_ratio: Option<f64>,
    /// `max_weight / mean_weight` when `worker_count >= 2` and `mean_weight > 0.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_to_mean_ratio: Option<f64>,
    /// Population coefficient of variation (`stddev / mean`) when `worker_count >= 2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cv: Option<f64>,
    pub possibly_truncated: bool,
    pub workers: Vec<RayonWorkerEntry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RayonCrate {
    RayonCore,
    Rayon,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum SchedulerModule {
    Registry,
    Sleep,
    Latch,
    JobDispatch,
    JoinScope,
    IteratorPlumbing,
    Other,
}

impl SchedulerModule {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Registry => "registry",
            Self::Sleep => "sleep",
            Self::Latch => "latch",
            Self::JobDispatch => "job_dispatch",
            Self::JoinScope => "join_scope",
            Self::IteratorPlumbing => "iterator_plumbing",
            Self::Other => "other",
        }
    }

    const fn owns_wait_callees(self) -> bool {
        matches!(self, Self::Sleep | Self::Latch | Self::Registry)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RayonFrameKind {
    Scheduler {
        module: SchedulerModule,
        /// True for wrappers like `in_worker` / `WorkerThread::execute` that run user closures.
        invokes_user_closure: bool,
    },
    Iterator,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StackLeafClass {
    NonRayon,
    Scheduler(SchedulerModule),
    Iterator,
    Application,
}

#[derive(Default)]
struct ThreadRayonCounts {
    worker_seen: bool,
    name: String,
    weight: u64,
    samples: u64,
    scheduler_weight: u64,
    scheduler_samples: u64,
    iterators_weight: u64,
    iterators_samples: u64,
    application_weight: u64,
    application_samples: u64,
}

impl ThreadRayonCounts {
    fn record(&mut self, (class, worker): (StackLeafClass, bool), weight: u64) {
        self.record_many((class, worker), 1, weight);
    }

    fn record_many(&mut self, (class, worker): (StackLeafClass, bool), samples: u64, weight: u64) {
        self.worker_seen |= worker;
        self.weight = self.weight.saturating_add(weight);
        self.samples = self.samples.saturating_add(samples);
        match class {
            StackLeafClass::Scheduler(_) => {
                self.scheduler_weight = self.scheduler_weight.saturating_add(weight);
                self.scheduler_samples = self.scheduler_samples.saturating_add(samples);
            }
            StackLeafClass::Iterator => {
                self.iterators_weight = self.iterators_weight.saturating_add(weight);
                self.iterators_samples = self.iterators_samples.saturating_add(samples);
            }
            StackLeafClass::Application => {
                self.application_weight = self.application_weight.saturating_add(weight);
                self.application_samples = self.application_samples.saturating_add(samples);
            }
            StackLeafClass::NonRayon => {}
        }
    }
}

/// Replaces comm-derived workers with exact rows captured before perf stack
/// collapse. Row tuples contain `(sample_count, period_weight)`.
pub(crate) fn summarize_folded_rayon_with_worker_rows(
    folded: &str,
    rows: &FoldedWorkerRows,
) -> Option<RayonProfileSummary> {
    let mut summary = summarize_folded_rayon(folded)?;
    summary.worker_balance = None;
    summary.caveats.retain(|note| {
        note != THREAD_COMM_CAVEAT && note != TRUNCATED_THREADS_CAVEAT && note != FOLDED_ROOT_CAVEAT
    });
    let mut workers = Vec::new();
    for (&(pid, tid), stacks) in rows {
        let mut counts = ThreadRayonCounts::default();
        for (stack, &(samples, weight)) in stacks {
            if samples == 0 || stack.is_empty() {
                continue;
            }
            let frames = stack.split(';').collect::<Vec<_>>();
            let (class, _, _, worker) = classify_stack(&frames);
            if class != StackLeafClass::NonRayon {
                counts.record_many((class, worker), samples, weight);
            }
        }
        if counts.worker_seen && counts.samples > 0 {
            workers.push(RayonWorkerEntry {
                id: format!("pid:{pid}/tid:{tid}"),
                tid: Some(u64::from(tid)),
                pid: Some(u64::from(pid)),
                name: format!("pid {pid} tid {tid}"),
                weight: counts.samples,
                percent_of_workers: 0.0,
                event_weight: Some(counts.weight),
                scheduler_weight: Some(counts.scheduler_weight),
                iterators_weight: Some(counts.iterators_weight),
                application_weight: Some(counts.application_weight),
            });
        }
    }
    if workers.is_empty() {
        if !summary
            .caveats
            .iter()
            .any(|note| note == NO_WORKER_ID_CAVEAT)
        {
            summary.caveats.push(NO_WORKER_ID_CAVEAT.to_owned());
        }
        return Some(summary);
    }
    summary.worker_balance = Some(build_worker_balance(
        RayonWorkerBasis::SampledThreadIds,
        workers,
        false,
    ));
    summary
        .caveats
        .retain(|note| note != NO_WORKER_ID_CAVEAT && note != THREAD_COMM_CAVEAT);
    Some(summary)
}

/// Incremental per-sample Rayon accumulator for native recorders that observe
/// `(tid, thread_name, frames, weight)` directly (such as macOS `xctrace`).
#[derive(Default)]
pub(crate) struct RayonSampleAccumulator {
    rayon_core_frames_seen: bool,
    rayon_iter_frames_seen: bool,
    matched_stacks: usize,
    total_stacks: usize,
    total_weight: u64,
    total_samples: u64,
    scheduler_weight: u64,
    scheduler_samples: u64,
    iterators_weight: u64,
    iterators_samples: u64,
    application_weight: u64,
    application_samples: u64,
    module_weights: BTreeMap<SchedulerModule, (u64, u64)>,
    by_tid: BTreeMap<u64, ThreadRayonCounts>,
    unassigned_rayon_samples: u64,
}

impl RayonSampleAccumulator {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records a single sample ordered root -> leaf.
    pub(crate) fn record_sample<'a>(
        &mut self,
        frames_root_to_leaf: impl IntoIterator<Item = &'a str>,
        weight: u64,
        tid: Option<u64>,
        thread_name: Option<&str>,
    ) -> bool {
        let frames: Vec<&str> = frames_root_to_leaf.into_iter().collect();
        let Some(class) = self.record_stack(&frames, weight) else {
            return false;
        };
        if let Some(tid) = tid {
            let entry = self.by_tid.entry(tid).or_insert_with(|| ThreadRayonCounts {
                name: thread_name
                    .filter(|name| !name.trim().is_empty())
                    .map_or_else(|| format!("tid {tid}"), str::to_owned),
                ..ThreadRayonCounts::default()
            });
            if entry.name.starts_with("tid ")
                && let Some(name) = thread_name.filter(|name| !name.trim().is_empty())
            {
                name.clone_into(&mut entry.name);
            }
            entry.record(class, weight);
        } else {
            self.unassigned_rayon_samples = self.unassigned_rayon_samples.saturating_add(1);
        }
        class.1
    }

    fn record_stack(&mut self, frames: &[&str], weight: u64) -> Option<(StackLeafClass, bool)> {
        if frames.is_empty() {
            return None;
        }
        self.total_stacks = self.total_stacks.saturating_add(1);
        self.total_weight = self.total_weight.saturating_add(weight);
        self.total_samples = self.total_samples.saturating_add(1);

        let (class, core_seen, iter_seen, worker) = classify_stack(frames);
        self.rayon_core_frames_seen |= core_seen;
        self.rayon_iter_frames_seen |= iter_seen;

        if class == StackLeafClass::NonRayon {
            return None;
        }

        self.matched_stacks = self.matched_stacks.saturating_add(1);
        match class {
            StackLeafClass::Scheduler(module) => {
                self.scheduler_weight = self.scheduler_weight.saturating_add(weight);
                self.scheduler_samples = self.scheduler_samples.saturating_add(1);
                let entry = self.module_weights.entry(module).or_default();
                entry.0 = entry.0.saturating_add(weight);
                entry.1 = entry.1.saturating_add(1);
            }
            StackLeafClass::Iterator => {
                self.iterators_weight = self.iterators_weight.saturating_add(weight);
                self.iterators_samples = self.iterators_samples.saturating_add(1);
            }
            StackLeafClass::Application => {
                self.application_weight = self.application_weight.saturating_add(weight);
                self.application_samples = self.application_samples.saturating_add(1);
            }
            StackLeafClass::NonRayon => unreachable!(),
        }

        // A submitting thread may run install, inject work or wait for a
        // result. Its time belongs in the breakdown, outside worker balance.
        Some((class, worker))
    }

    #[must_use]
    pub(crate) fn finish(mut self, use_sample_counts: bool) -> Option<RayonProfileSummary> {
        if self.matched_stacks == 0 {
            return None;
        }
        let pick = |weight: u64, samples: u64| if use_sample_counts { samples } else { weight };
        let workers: Vec<RayonWorkerEntry> = std::mem::take(&mut self.by_tid)
            .into_iter()
            .filter(|(_, counts)| counts.worker_seen)
            .filter_map(|(tid, counts)| {
                let weight = pick(counts.weight, counts.samples);
                (weight > 0).then(|| RayonWorkerEntry {
                    id: format!("tid:{tid}"),
                    tid: Some(tid),
                    pid: None,
                    name: counts.name,
                    weight,
                    percent_of_workers: 0.0,
                    event_weight: None,
                    scheduler_weight: Some(pick(counts.scheduler_weight, counts.scheduler_samples)),
                    iterators_weight: Some(pick(counts.iterators_weight, counts.iterators_samples)),
                    application_weight: Some(pick(
                        counts.application_weight,
                        counts.application_samples,
                    )),
                })
            })
            .collect();

        let mut caveats = vec![BASE_SAMPLED_CAVEAT.to_owned()];
        let worker_balance = if workers.is_empty() {
            caveats.push(NO_WORKER_ID_CAVEAT.to_owned());
            None
        } else {
            if self.unassigned_rayon_samples > 0 {
                caveats.push(format!(
                    "{} Rayon sample(s) lacked a thread ID and were excluded from worker imbalance",
                    self.unassigned_rayon_samples
                ));
            }
            Some(build_worker_balance(
                RayonWorkerBasis::SampledThreadIds,
                workers,
                false,
            ))
        };

        self.into_summary(use_sample_counts, worker_balance, caveats)
    }

    fn into_summary(
        self,
        use_sample_counts: bool,
        worker_balance: Option<RayonWorkerBalance>,
        caveats: Vec<String>,
    ) -> Option<RayonProfileSummary> {
        let pick = |weight: u64, samples: u64| if use_sample_counts { samples } else { weight };
        let total_weight = pick(self.total_weight, self.total_samples);
        if total_weight == 0 {
            return None;
        }
        let scheduler_weight = pick(self.scheduler_weight, self.scheduler_samples);
        let iterators_weight = pick(self.iterators_weight, self.iterators_samples);
        let application_weight = pick(self.application_weight, self.application_samples);
        let rayon_weight = scheduler_weight
            .saturating_add(iterators_weight)
            .saturating_add(application_weight);
        if rayon_weight == 0 {
            return None;
        }
        let non_rayon_weight = total_weight.saturating_sub(rayon_weight);

        let module_weights: BTreeMap<_, _> = self
            .module_weights
            .into_iter()
            .map(|(module, (w, s))| (module, pick(w, s)))
            .filter(|&(_, w)| w > 0)
            .collect();

        let detected_via = RayonDetectionEvidence {
            rayon_core_frames_seen: self.rayon_core_frames_seen,
            rayon_iter_frames_seen: self.rayon_iter_frames_seen,
            matched_stacks: self.matched_stacks,
            total_stacks: self.total_stacks,
        };
        let share = |weight: u64| RayonWorkShare {
            weight,
            percent_of_rayon: percentage(weight, rayon_weight),
            percent_of_total: percentage(weight, total_weight),
        };
        let mut scheduler_modules: Vec<RayonModuleEntry> = module_weights
            .into_iter()
            .filter(|&(_, weight)| weight > 0)
            .map(|(module, weight)| RayonModuleEntry {
                module: module.as_str().to_owned(),
                weight,
                percent_of_scheduler: if scheduler_weight > 0 {
                    percentage(weight, scheduler_weight)
                } else {
                    0.0
                },
                percent_of_rayon: percentage(weight, rayon_weight),
            })
            .collect();
        scheduler_modules.sort_by(|left, right| {
            right
                .weight
                .cmp(&left.weight)
                .then_with(|| left.module.cmp(&right.module))
        });
        Some(RayonProfileSummary {
            schema_version: RAYON_SUMMARY_SCHEMA_VERSION,
            detected_via,
            total_weight,
            rayon_weight,
            rayon_percent: percentage(rayon_weight, total_weight),
            non_rayon_weight,
            non_rayon_percent: percentage(non_rayon_weight, total_weight),
            work: RayonWorkBreakdown {
                scheduler: share(scheduler_weight),
                iterators: share(iterators_weight),
                application: share(application_weight),
            },
            scheduler_modules,
            worker_balance,
            hardware: None,
            caveats,
        })
    }
}

/// Detects native Rayon execution and summarizes sampled scheduler vs
/// application work from folded stack text without external thread metadata.
///
/// Returns `None` when no recognized `rayon_core::` or `rayon::` frames appear
/// or when total parsed weight is zero.
#[must_use]
pub fn summarize_folded_rayon(folded: &str) -> Option<RayonProfileSummary> {
    summarize_folded_inner(folded, None, false)
}

/// Summarizes Rayon work while omitting worker balance when exact sample IDs
/// are unavailable.
pub(crate) fn summarize_folded_rayon_without_worker_balance(
    folded: &str,
) -> Option<RayonProfileSummary> {
    let mut summary = summarize_folded_rayon(folded)?;
    summary.worker_balance = None;
    summary.caveats.retain(|note| {
        note != THREAD_COMM_CAVEAT
            && note != FOLDED_ROOT_CAVEAT
            && note != TRUNCATED_THREADS_CAVEAT
            && note != NO_WORKER_ID_CAVEAT
    });
    summary.caveats.push(NO_WORKER_ID_CAVEAT.to_owned());
    Some(summary)
}

/// Detects native Rayon execution and summarizes sampled work and worker
/// imbalance using both folded stacks and native `profile.threads` metadata
/// (such as Linux `perf`).
///
/// Returns `None` when no recognized `rayon_core::` or `rayon::` frames appear
/// or when total parsed weight is zero.
#[must_use]
pub fn summarize_folded_rayon_with_threads(
    folded: &str,
    threads: &[ThreadProfileSummary],
    thread_limit_reached: bool,
) -> Option<RayonProfileSummary> {
    summarize_folded_inner(folded, Some(threads), thread_limit_reached)
}

/// Replaces `summary.worker_balance` with recorder-backed worker metadata
/// (for example, loaded from `summary.json` during `hotlap analyze`).
pub fn merge_worker_balance(summary: &mut RayonProfileSummary, balance: RayonWorkerBalance) {
    let caveat = match balance.basis {
        RayonWorkerBasis::SampledThreadIds => None,
        RayonWorkerBasis::ProfileThreadsByComm => Some(THREAD_COMM_CAVEAT),
        RayonWorkerBasis::FoldedRootFrames => Some(FOLDED_ROOT_CAVEAT),
    };
    summary
        .caveats
        .retain(|note| note != NO_WORKER_ID_CAVEAT && note != FOLDED_ROOT_CAVEAT);
    if let Some(note) = caveat
        && !summary.caveats.iter().any(|existing| existing == note)
    {
        summary.caveats.push(note.to_owned());
    }
    if balance.possibly_truncated
        && !summary
            .caveats
            .iter()
            .any(|existing| existing == TRUNCATED_THREADS_CAVEAT)
    {
        summary.caveats.push(TRUNCATED_THREADS_CAVEAT.to_owned());
    }
    summary.worker_balance = Some(balance);
}

fn summarize_folded_inner(
    folded: &str,
    threads: Option<&[ThreadProfileSummary]>,
    thread_limit_reached: bool,
) -> Option<RayonProfileSummary> {
    if !folded.contains("rayon") {
        return None;
    }
    let mut totals = RayonSampleAccumulator::new();
    let mut by_root: BTreeMap<&str, ThreadRayonCounts> = BTreeMap::new();
    let mut frames = Vec::new();

    for raw_line in folded.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let Some((stack, raw_weight)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(weight) = raw_weight.parse::<u64>() else {
            continue;
        };
        if weight == 0 || stack.is_empty() {
            continue;
        }
        frames.clear();
        frames.extend(stack.split(';').filter(|frame| !frame.is_empty()));
        if let Some(class) = totals.record_stack(&frames, weight) {
            by_root.entry(frames[0]).or_default().record(class, weight);
        }
    }
    by_root.retain(|_, counts| counts.worker_seen);
    if totals.matched_stacks == 0 {
        return None;
    }

    let mut caveats = vec![BASE_SAMPLED_CAVEAT.to_owned()];
    let worker_balance = if let Some(threads) = threads.filter(|t| !t.is_empty()) {
        profile_threads_balance(threads, &by_root, thread_limit_reached, &mut caveats)
    } else {
        folded_root_balance(by_root, &mut caveats)
    };

    totals.into_summary(false, worker_balance, caveats)
}

fn profile_threads_balance(
    threads: &[ThreadProfileSummary],
    rayon_comms: &BTreeMap<&str, ThreadRayonCounts>,
    thread_limit_reached: bool,
    caveats: &mut Vec<String>,
) -> Option<RayonWorkerBalance> {
    let mut workers = Vec::new();
    for thread in threads {
        let normalized = thread.comm.replace(' ', "_");
        if rayon_comms.contains_key(thread.comm.as_str())
            || rayon_comms.contains_key(normalized.as_str())
        {
            workers.push(RayonWorkerEntry {
                id: format!("tid:{}", thread.tid),
                tid: Some(u64::from(thread.tid)),
                pid: thread.pid.map(u64::from),
                name: thread.comm.clone(),
                weight: u64::try_from(thread.samples).unwrap_or(u64::MAX),
                percent_of_workers: 0.0,
                event_weight: Some(thread.weighted_samples),
                scheduler_weight: None,
                iterators_weight: None,
                application_weight: None,
            });
        }
    }
    if workers.is_empty() {
        caveats.push(NO_WORKER_ID_CAVEAT.to_owned());
        return None;
    }
    caveats.push(THREAD_COMM_CAVEAT.to_owned());
    let possibly_truncated = thread_limit_reached;
    if possibly_truncated {
        caveats.push(TRUNCATED_THREADS_CAVEAT.to_owned());
    }
    Some(build_worker_balance(
        RayonWorkerBasis::ProfileThreadsByComm,
        workers,
        possibly_truncated,
    ))
}

fn folded_root_balance(
    by_root: BTreeMap<&str, ThreadRayonCounts>,
    caveats: &mut Vec<String>,
) -> Option<RayonWorkerBalance> {
    let eligible: Vec<RayonWorkerEntry> = by_root
        .into_iter()
        .filter(|(root, counts)| counts.weight > 0 && is_likely_thread_root(root))
        .map(|(root, counts)| RayonWorkerEntry {
            id: root.to_owned(),
            tid: None,
            pid: None,
            name: root.to_owned(),
            weight: counts.weight,
            percent_of_workers: 0.0,
            event_weight: None,
            scheduler_weight: Some(counts.scheduler_weight),
            iterators_weight: Some(counts.iterators_weight),
            application_weight: Some(counts.application_weight),
        })
        .collect();
    if eligible.len() < 2 {
        caveats.push(NO_WORKER_ID_CAVEAT.to_owned());
        return None;
    }
    caveats.push(FOLDED_ROOT_CAVEAT.to_owned());
    Some(build_worker_balance(
        RayonWorkerBasis::FoldedRootFrames,
        eligible,
        false,
    ))
}

fn is_likely_thread_root(frame: &str) -> bool {
    let frame = deannotate(frame);
    if frame.is_empty()
        || frame.contains("::")
        || frame.contains('(')
        || frame.contains(')')
        || frame.starts_with("0x")
        || frame.starts_with('[')
    {
        return false;
    }
    !matches!(
        frame,
        "thread_start"
            | "_pthread_start"
            | "pthread_start"
            | "start_thread"
            | "clone"
            | "clone3"
            | "kernel_thread"
            | "start"
            | "_start"
            | "main"
            | "__libc_start_main"
            | "__libc_start_call_main"
            | "dyld_start"
            | "entry_SYSCALL_64"
            | "all"
    )
}

fn build_worker_balance(
    basis: RayonWorkerBasis,
    mut workers: Vec<RayonWorkerEntry>,
    possibly_truncated: bool,
) -> RayonWorkerBalance {
    let total_weight = workers
        .iter()
        .fold(0_u64, |sum, w| sum.saturating_add(w.weight));
    for worker in &mut workers {
        worker.percent_of_workers = if total_weight > 0 {
            percentage(worker.weight, total_weight)
        } else {
            0.0
        };
    }
    workers.sort_by(|left, right| {
        right
            .weight
            .cmp(&left.weight)
            .then_with(|| left.id.cmp(&right.id))
    });
    let worker_count = workers.len();
    let worker_count_u64 = u64::try_from(worker_count).unwrap_or(u64::MAX);
    let min_weight = workers.iter().map(|w| w.weight).min().unwrap_or(0);
    let max_weight = workers.iter().map(|w| w.weight).max().unwrap_or(0);
    let mean_weight = if worker_count > 0 {
        count_as_f64(total_weight) / count_as_f64(worker_count_u64)
    } else {
        0.0
    };
    let (max_to_min_ratio, max_to_mean_ratio, cv) = if worker_count >= 2 && mean_weight > 0.0 {
        let max_to_min =
            (min_weight > 0).then(|| count_as_f64(max_weight) / count_as_f64(min_weight));
        let max_to_mean = Some(count_as_f64(max_weight) / mean_weight);
        let variance = workers
            .iter()
            .map(|w| {
                let delta = count_as_f64(w.weight) - mean_weight;
                delta * delta
            })
            .sum::<f64>()
            / count_as_f64(worker_count_u64);
        let cv = Some(variance.sqrt() / mean_weight);
        (max_to_min, max_to_mean, cv)
    } else {
        (None, None, None)
    };
    RayonWorkerBalance {
        basis,
        worker_count,
        total_weight,
        min_weight,
        max_weight,
        mean_weight,
        max_to_min_ratio,
        max_to_mean_ratio,
        cv,
        possibly_truncated,
        workers,
    }
}

/// Renders a human-readable Rayon summary section with external strings
/// sanitized via [`printable_field`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn render_rayon_summary_text(summary: &RayonProfileSummary, unit: &str) -> String {
    let unit = printable_field(unit);
    let mut out = String::new();
    out.push_str("Rayon (sampled CPU stacks)\n");
    let crates = match (
        summary.detected_via.rayon_core_frames_seen,
        summary.detected_via.rayon_iter_frames_seen,
    ) {
        (true, true) => "rayon_core + rayon frames",
        (true, false) => "rayon_core frames",
        (false, true) => "rayon frames",
        (false, false) => "none",
    };
    let _ = writeln!(
        out,
        "  detected: {crates} ({} / {} stacks)",
        summary.detected_via.matched_stacks, summary.detected_via.total_stacks
    );
    let _ = writeln!(
        out,
        "  rayon share: {} / {} {unit} ({:.2}%); non-rayon: {} ({:.2}%)",
        summary.rayon_weight,
        summary.total_weight,
        summary.rayon_percent,
        summary.non_rayon_weight,
        summary.non_rayon_percent
    );
    let _ = writeln!(
        out,
        "  work breakdown (of rayon): scheduler {} ({:.2}%), iterators {} ({:.2}%), application {} ({:.2}%)",
        summary.work.scheduler.weight,
        summary.work.scheduler.percent_of_rayon,
        summary.work.iterators.weight,
        summary.work.iterators.percent_of_rayon,
        summary.work.application.weight,
        summary.work.application.percent_of_rayon
    );
    if !summary.scheduler_modules.is_empty() {
        out.push_str("  scheduler modules:\n");
        for entry in &summary.scheduler_modules {
            let _ = writeln!(
                out,
                "    {}: {} ({:.2}% of scheduler, {:.2}% of rayon)",
                entry.module, entry.weight, entry.percent_of_scheduler, entry.percent_of_rayon
            );
        }
    }
    if let Some(balance) = &summary.worker_balance {
        render_balance(&mut out, balance);
    }
    if let Some(hardware) = &summary.hardware {
        out.push_str("  hardware placement (sample counts, not utilization):\n");
        let _ = writeln!(
            out,
            "    source: {}; {} workers, {} samples across {} CPU/core IDs",
            hardware.source.as_str(),
            hardware.sampled_workers,
            hardware.samples_with_cpu,
            hardware.cpus.len()
        );
        if hardware.workers_observed_on_multiple_cpus > 0 {
            let _ = writeln!(
                out,
                "    workers observed on multiple CPUs: {}",
                hardware.workers_observed_on_multiple_cpus
            );
        }
        if hardware.observed_cpu_change_lower_bound > 0 {
            let _ = writeln!(
                out,
                "    observed CPU changes between timestamp-ordered samples (lower bound, not exact migrations): {}",
                hardware.observed_cpu_change_lower_bound
            );
        }
        for cpu in &hardware.cpus {
            let _ = writeln!(out, "    CPU/core {}: {} samples", cpu.cpu, cpu.samples);
        }
        if let Some(locality) = &hardware.numa_locality {
            let _ = writeln!(
                out,
                "    topology: {} ({} node(s){}); {} workers sampled across nodes",
                printable_field(&locality.topology_source),
                locality.available_nodes,
                if locality.is_uma { ", UMA" } else { "" },
                locality.workers_observed_on_multiple_nodes
            );
            for node in &locality.nodes {
                let _ = writeln!(
                    out,
                    "    NUMA node {}: {} CPU samples",
                    node.node, node.samples
                );
            }
            let _ = writeln!(
                out,
                "    locality limit: {}",
                printable_field(&locality.attribution_limit)
            );
        }
        for counter in &hardware.counters {
            let scope = match counter.attribution {
                super::rayon_hardware::CounterAttribution::PerRayonWorker => "per-Rayon-worker",
                super::rayon_hardware::CounterAttribution::ProcessWide => "process-wide",
                super::rayon_hardware::CounterAttribution::SystemWide => "system-wide",
            };
            let _ = writeln!(
                out,
                "    counter {:?} {} {} [{}], via {}",
                counter.metric,
                counter.value,
                printable_field(&counter.unit),
                scope,
                printable_field(&counter.provenance)
            );
            if let Some(caveat) = &counter.caveat {
                let _ = writeln!(out, "      caveat: {}", printable_field(caveat));
            }
        }
        for unavailable in &hardware.unavailable {
            let _ = writeln!(
                out,
                "    unavailable {:?}: {}",
                unavailable.metric,
                printable_field(&unavailable.reason)
            );
        }
    }
    if !summary.caveats.is_empty() {
        out.push_str("  caveats:\n");
        for caveat in &summary.caveats {
            let _ = writeln!(out, "    - {}", printable_field(caveat));
        }
    }
    out
}

fn render_balance(out: &mut String, balance: &RayonWorkerBalance) {
    let _ = writeln!(
        out,
        "  worker imbalance (basis: {}{}, {} workers{}):",
        balance.basis.as_str(),
        if balance.workers.iter().any(|w| w.event_weight.is_some()) {
            " in samples"
        } else {
            ""
        },
        balance.worker_count,
        if balance.possibly_truncated {
            ", possibly truncated"
        } else {
            ""
        }
    );
    let mut metrics = format!(
        "    min {}, mean {:.2}, max {}",
        balance.min_weight, balance.mean_weight, balance.max_weight
    );
    if let Some(ratio) = balance.max_to_min_ratio {
        let _ = write!(metrics, ", max/min {ratio:.2}x");
    }
    if let Some(ratio) = balance.max_to_mean_ratio {
        let _ = write!(metrics, ", max/mean {ratio:.2}x");
    }
    if let Some(cv) = balance.cv {
        let _ = write!(metrics, ", cv {cv:.2}");
    }
    out.push_str(&metrics);
    out.push('\n');
    for worker in &balance.workers {
        let name = printable_field(&worker.name);
        let label = match worker.tid {
            Some(tid) => format!("tid {tid} ({name})"),
            None => name,
        };
        let _ = write!(
            out,
            "    {label}: {} ({:.2}%)",
            worker.weight, worker.percent_of_workers
        );
        if let Some(weight) = worker.event_weight {
            let _ = write!(out, ", event weight {weight}");
        }
        if let (Some(sched), Some(iter), Some(app)) = (
            worker.scheduler_weight,
            worker.iterators_weight,
            worker.application_weight,
        ) {
            let _ = write!(
                out,
                " [scheduler {sched}, iterators {iter}, application {app}]"
            );
        }
        out.push('\n');
    }
}

pub(crate) fn is_worker_stack(frames: &[&str]) -> bool {
    classify_stack(frames).3
}

pub(crate) fn classify_lane(frames: &[&str]) -> Option<&'static str> {
    match classify_stack(frames).0 {
        StackLeafClass::NonRayon => None,
        StackLeafClass::Scheduler(_) => Some("scheduler"),
        StackLeafClass::Iterator => Some("iterator"),
        StackLeafClass::Application => Some("application"),
    }
}

fn classify_stack(frames: &[&str]) -> (StackLeafClass, bool, bool, bool) {
    let mut worker = false;
    let mut core_seen = false;
    let mut iter_seen = false;
    let mut deepest_rayon: Option<(usize, RayonFrameKind)> = None;

    for (idx, &raw_frame) in frames.iter().enumerate() {
        let Some((krate, path)) = parse_rayon_frame(raw_frame) else {
            continue;
        };
        match krate {
            RayonCrate::RayonCore => {
                core_seen = true;
                worker |= path.starts_with("registry::main_loop")
                    || path.starts_with("registry::WorkerThread")
                    || path.starts_with("registry::ThreadBuilder")
                    || path.starts_with("sleep::Sleep::sleep");
            }
            RayonCrate::Rayon => iter_seen = true,
        }
        deepest_rayon = Some((idx, classify_rayon_frame(krate, path)));
    }

    let Some((last_idx, last_kind)) = deepest_rayon else {
        return (StackLeafClass::NonRayon, false, false, false);
    };

    let class = if last_idx + 1 == frames.len() {
        match last_kind {
            RayonFrameKind::Scheduler { module, .. } => StackLeafClass::Scheduler(module),
            RayonFrameKind::Iterator => StackLeafClass::Iterator,
        }
    } else if let RayonFrameKind::Scheduler {
        module,
        invokes_user_closure: false,
    } = last_kind
        && module.owns_wait_callees()
        && frames[last_idx + 1..]
            .iter()
            .all(|&callee| is_scheduler_wait_or_sync_frame(callee, module))
    {
        StackLeafClass::Scheduler(module)
    } else {
        StackLeafClass::Application
    };
    (class, core_seen, iter_seen, worker)
}

fn classify_rayon_frame(krate: RayonCrate, path: &str) -> RayonFrameKind {
    match krate {
        RayonCrate::RayonCore => {
            if let Some(rest) = path.strip_prefix("registry::") {
                let invokes_user_closure = is_registry_closure_wrapper(rest);
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::Registry,
                    invokes_user_closure,
                }
            } else if path.starts_with("sleep::") {
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::Sleep,
                    invokes_user_closure: false,
                }
            } else if path.starts_with("latch::") {
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::Latch,
                    invokes_user_closure: false,
                }
            } else if path.starts_with("job::") || path.starts_with("unwind::") {
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::JobDispatch,
                    invokes_user_closure: true,
                }
            } else if path.starts_with("join::")
                || path.starts_with("scope::")
                || path.starts_with("spawn::")
                || path.starts_with("broadcast::")
                || path.starts_with("thread_pool::")
            {
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::JoinScope,
                    invokes_user_closure: true,
                }
            } else {
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::Other,
                    invokes_user_closure: true,
                }
            }
        }
        RayonCrate::Rayon => {
            if path.starts_with("iter::plumbing::") {
                RayonFrameKind::Scheduler {
                    module: SchedulerModule::IteratorPlumbing,
                    invokes_user_closure: true,
                }
            } else {
                RayonFrameKind::Iterator
            }
        }
    }
}

fn is_registry_closure_wrapper(registry_rest: &str) -> bool {
    registry_rest.starts_with("in_worker")
        || registry_rest.starts_with("WorkerThread::execute")
        || registry_rest.starts_with("Registry::in_worker")
        || registry_rest.starts_with("ThreadPool::spawn_worker_thread")
}

/// Parses the owning crate path from a demangled Rust frame without substring
/// heuristics.
///
/// Recognizes:
/// - `rayon_core::...`
/// - `rayon::...`
/// - `<Type as rayon_core::Trait>::...` and `<Type as rayon::Trait>::...`
///   (only when ` as ` occurs at outer angle-bracket depth 1)
/// - `<rayon_core::Type>::...` and `<rayon::Type>::...` (inherent impl without
///   a top-level ` as `)
///
/// Rejects substrings (`crayon::`, `rayon_ext::`, `app::rayon::`,
/// `hotlap_rayon::`), and generic type arguments (`app::Wrap<rayon::Foo>`).
fn parse_rayon_frame(raw_frame: &str) -> Option<(RayonCrate, &str)> {
    let frame = deannotate(raw_frame);
    if let Some(rest) = frame.strip_prefix("rayon_core::") {
        return Some((RayonCrate::RayonCore, rest));
    }
    if let Some(rest) = frame.strip_prefix("rayon::") {
        return Some((RayonCrate::Rayon, rest));
    }
    let inner = frame.strip_prefix('<')?;
    let bytes = inner.as_bytes();
    let mut depth = 1_usize;
    let mut as_start: Option<usize> = None;
    let mut close_idx: Option<usize> = None;

    for (idx, &byte) in bytes.iter().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' => {
                // Skip `->` arrows in function/closure signatures inside generics.
                if idx > 0 && bytes[idx - 1] == b'-' {
                    continue;
                }
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_idx = Some(idx);
                    break;
                }
            }
            b' ' if depth == 1 && bytes[idx..].starts_with(b" as ") => {
                as_start = Some(idx + 4);
            }
            _ => {}
        }
    }

    let close_idx = close_idx?;
    let target = match as_start {
        Some(start) if start < close_idx => &inner[start..close_idx],
        Some(_) => return None,
        None => &inner[..close_idx],
    };

    if let Some(rest) = target.strip_prefix("rayon_core::") {
        Some((RayonCrate::RayonCore, rest))
    } else if let Some(rest) = target.strip_prefix("rayon::") {
        Some((RayonCrate::Rayon, rest))
    } else {
        None
    }
}

fn is_scheduler_wait_or_sync_frame(raw_frame: &str, module: SchedulerModule) -> bool {
    const PATH_PREFIXES: &[&str] = &[
        "std::thread::park",
        "std::thread::yield_now",
        "std::sys::pal::",
        "std::sys::sync::",
        "std::sys::unix::locks::",
        "std::sync::condvar::",
        "std::sync::mutex::",
        "std::sync::poison::condvar::",
        "std::sync::poison::mutex::",
        "std::sync::nonpoison::",
        "core::hint::spin_loop",
        "parking_lot::",
        "parking_lot_core::",
    ];
    if raw_frame.ends_with("_[k]") || syscall_name(raw_frame).is_some() {
        return true;
    }
    let frame = deannotate(raw_frame);
    if module == SchedulerModule::Registry && frame.starts_with("crossbeam_deque::") {
        return true;
    }
    if PATH_PREFIXES.iter().any(|prefix| frame.starts_with(prefix)) {
        return true;
    }
    matches!(
        frame,
        "futex"
            | "syscall"
            | "sched_yield"
            | "pthread_cond_wait"
            | "pthread_cond_timedwait"
            | "pthread_cond_signal"
            | "pthread_cond_broadcast"
            | "pthread_mutex_lock"
            | "pthread_mutex_unlock"
            | "pthread_mutex_trylock"
            | "_pthread_cond_wait"
            | "_pthread_cond_timedwait"
            | "_pthread_mutex_lock"
            | "_pthread_mutex_unlock"
            | "_pthread_mutex_firstfit_lock_slow"
            | "_pthread_mutex_firstfit_unlock_slow"
            | "_pthread_mutex_firstfit_lock_wait"
            | "swtch_pri"
            | "os_unfair_lock_lock"
            | "os_unfair_lock_lock_slow"
            | "os_unfair_lock_unlock"
            | "cerror"
            | "cerror_nocancel"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_substring_and_generic_false_positives() {
        for frame in [
            "crayon::render::tile",
            "app::rayon::config::load",
            "app::rayon_core::shim",
            "rayon_ext::adapter::run",
            "rayon_metrics::flush",
            "my_rayon::execute",
            "hotlap_rayon::scope",
            "<app::Wrap<rayon::iter::Empty<u32>> as core::fmt::Debug>::fmt",
            "<app::Wrap<rayon_core::ThreadPool>>::run",
            "std::sys::backtrace::__rust_begin_short_backtrace::<rayon_core::registry::ThreadPool::spawn_worker_thread::{{closure}}, ()>",
            "core::ops::function::FnOnce::call_once::<rayon_core::join::join_context::{{closure}}>",
            "rayon-0",
        ] {
            assert_eq!(
                parse_rayon_frame(frame),
                None,
                "unexpected match for {frame}"
            );
        }
    }

    #[test]
    fn parses_real_rayon_and_trait_impl_frames() {
        assert_eq!(
            parse_rayon_frame("rayon_core::registry::WorkerThread::wait_until_cold_[i]"),
            Some((
                RayonCrate::RayonCore,
                "registry::WorkerThread::wait_until_cold"
            ))
        );
        assert_eq!(
            parse_rayon_frame(
                "<rayon_core::job::StackJob<L,F,R> as rayon_core::job::Job>::execute"
            ),
            Some((RayonCrate::RayonCore, "job::Job"))
        );
        assert_eq!(
            parse_rayon_frame("<rayon_core::registry::Registry>::broadcast"),
            Some((RayonCrate::RayonCore, "registry::Registry"))
        );
        assert_eq!(
            parse_rayon_frame(
                "<core::iter::adapters::filter::Filter<I, fn(&u8) -> bool> as rayon::iter::ParallelIterator>::for_each"
            ),
            Some((RayonCrate::Rayon, "iter::ParallelIterator"))
        );
        assert_eq!(
            parse_rayon_frame("rayon::iter::plumbing::bridge_producer_consumer::helper"),
            Some((
                RayonCrate::Rayon,
                "iter::plumbing::bridge_producer_consumer::helper"
            ))
        );
    }

    #[test]
    fn non_rayon_profile_returns_none_even_with_rayon_thread_name() {
        let folded = "\
rayon-0;app::compute;crayon::blend 50
rayon-1;app::rayon::helper;app::rayon_core::wrap 30
main;hotlap_rayon::instrument 20
";
        assert_eq!(summarize_folded_rayon(folded), None);
    }

    #[test]
    fn classifies_scheduler_wait_vs_app_sync_honestly() {
        let folded = "\
rayon-0;rayon_core::registry::WorkerThread::wait_until_cold;rayon_core::sleep::Sleep::sleep;std::thread::park;__psynch_cvwait 40
rayon-0;rayon_core::registry::WorkerThread::wait_until_cold;crossbeam_deque::deque::Stealer::steal 15
rayon-0;rayon_core::registry::WorkerThread::wait_until_cold;rayon_core::latch::LockLatch::wait_and_reset;std::sync::mutex::Mutex::lock;futex_wait_[k] 10
rayon-1;rayon_core::registry::WorkerThread::execute;rayon_core::job::JobRef::execute;std::sync::mutex::Mutex::lock;futex_wait_[k] 20
rayon-1;rayon_core::registry::WorkerThread::execute;rayon_core::job::JobRef::execute;my_app::process;std::thread::park;__psynch_cvwait 25
rayon-1;rayon_core::join::join_context;rayon::iter::plumbing::bridge_producer_consumer::helper 5
rayon-1;rayon_core::join::join_context;rayon::slice::quicksort::recurse 15
main;my_app::startup 10
";
        let summary = summarize_folded_rayon(folded).expect("rayon summary");
        assert_eq!(summary.total_weight, 140);
        assert_eq!(summary.rayon_weight, 130);
        assert_eq!(summary.non_rayon_weight, 10);
        assert_eq!(summary.work.scheduler.weight, 70);
        assert_eq!(summary.work.iterators.weight, 15);
        assert_eq!(summary.work.application.weight, 45);
        assert_eq!(summary.detected_via.matched_stacks, 7);
        assert_eq!(summary.detected_via.total_stacks, 8);
        assert!(summary.detected_via.rayon_core_frames_seen);
        assert!(summary.detected_via.rayon_iter_frames_seen);

        let balance = summary
            .worker_balance
            .as_ref()
            .expect("folded root balance");
        assert_eq!(balance.basis, RayonWorkerBasis::FoldedRootFrames);
        assert_eq!(balance.worker_count, 2);
        assert_eq!(balance.min_weight, 65);
        assert_eq!(balance.max_weight, 65);
        assert_eq!(balance.max_to_min_ratio, Some(1.0));
        assert_eq!(balance.cv, Some(0.0));
    }

    #[test]
    fn sample_accumulator_handles_unnamed_workers_by_tid_and_fallback_counts() {
        let mut acc = RayonSampleAccumulator::new();
        acc.record_sample(
            [
                "thread_start",
                "rayon_core::registry::main_loop",
                "app::work",
            ],
            1000,
            Some(10),
            None,
        );
        acc.record_sample(
            [
                "thread_start",
                "rayon_core::registry::main_loop",
                "app::work",
            ],
            500,
            Some(11),
            Some("worker\n1"),
        );
        acc.record_sample(
            [
                "thread_start",
                "rayon_core::registry::WorkerThread::wait_until_cold",
                "rayon_core::sleep::Sleep::sleep",
                "__psynch_cvwait",
            ],
            500,
            Some(11),
            Some("worker\n1"),
        );
        let summary = acc.finish(false).expect("rayon summary");
        let balance = summary.worker_balance.as_ref().expect("worker balance");
        assert_eq!(balance.basis, RayonWorkerBasis::SampledThreadIds);
        assert_eq!(balance.worker_count, 2);
        assert_eq!(balance.min_weight, 1000);
        assert_eq!(balance.max_weight, 1000);
        assert_eq!(balance.workers[0].tid, Some(10));
        assert_eq!(balance.workers[0].application_weight, Some(1000));
        assert_eq!(balance.workers[1].tid, Some(11));
        assert_eq!(balance.workers[1].scheduler_weight, Some(500));
        assert_eq!(balance.workers[1].application_weight, Some(500));

        let rendered = render_rayon_summary_text(&summary, "nanoseconds");
        assert!(rendered.contains("worker 1"));
        assert!(!rendered.contains("worker\n1"));
    }

    #[test]
    fn resolved_worker_rows_keep_pid_tid_identity_and_period_weights() {
        let folded = "rayon-0;rayon_core::registry::main_loop;app::work 240";
        let mut rows = BTreeMap::new();
        for tid in 1..=24_u32 {
            rows.insert(
                (9, tid),
                BTreeMap::from([(
                    "rayon_core::registry::main_loop;app::work".to_owned(),
                    (2, u64::from(tid) * 10),
                )]),
            );
        }
        rows.insert(
            (10, 1),
            BTreeMap::from([(
                "rayon_core::registry::main_loop;app::work".to_owned(),
                (3, 75),
            )]),
        );

        let summary = summarize_folded_rayon_with_worker_rows(folded, &rows)
            .expect("Rayon worker row summary");
        let balance = summary.worker_balance.expect("exact worker balance");
        assert_eq!(balance.worker_count, 25);
        assert_eq!(balance.total_weight, 51);
        let first = balance
            .workers
            .iter()
            .find(|worker| worker.id == "pid:9/tid:1")
            .expect("first PID/TID worker");
        assert_eq!(first.weight, 2);
        assert_eq!(first.event_weight, Some(10));
        let reused_tid = balance
            .workers
            .iter()
            .find(|worker| worker.id == "pid:10/tid:1")
            .expect("same TID under a second PID");
        assert_eq!(reused_tid.weight, 3);
        assert_eq!(reused_tid.event_weight, Some(75));

        let unavailable = summarize_folded_rayon_without_worker_balance(folded)
            .expect("aggregate Rayon summary without worker rows");
        assert!(unavailable.worker_balance.is_none());
        assert!(
            unavailable
                .caveats
                .contains(&NO_WORKER_ID_CAVEAT.to_owned())
        );
    }

    #[test]
    fn submitting_threads_contribute_to_rayon_time_but_not_worker_balance() {
        let mut samples = RayonSampleAccumulator::new();
        samples.record_sample(
            [
                "main",
                "<rayon_core::thread_pool::ThreadPool>::install",
                "rayon_core::registry::in_worker_cold",
            ],
            1,
            Some(1),
            Some("main"),
        );
        for id in [2, 3] {
            samples.record_sample(
                ["rayon_core::registry::main_loop", "app::render"],
                50,
                Some(id),
                None,
            );
        }
        let summary = samples.finish(false).unwrap();
        assert_eq!(summary.rayon_weight, 101);
        let balance = summary.worker_balance.unwrap();
        assert_eq!(balance.worker_count, 2);
        assert_eq!(balance.max_to_min_ratio, Some(1.0));
        let caller =
            summarize_folded_rayon("main;rayon_core::thread_pool::ThreadPool::install 1").unwrap();
        assert!(caller.worker_balance.is_none());
    }

    #[test]
    fn perf_worker_balance_separates_frequency_samples_from_adaptive_periods() {
        let folded = "a;rayon_core::registry::main_loop;app::work 9000\nb;rayon_core::registry::main_loop;app::work 10";
        let threads = [(1, "a", 9000), (2, "b", 10)].map(|(tid, comm, weighted_samples)| {
            ThreadProfileSummary {
                tid,
                comm: comm.into(),
                weighted_samples,
                samples: 10,
                pid: Some(5),
                first_sample_ns: None,
                last_sample_ns: None,
                cpus: vec![],
            }
        });
        let summary = summarize_folded_rayon_with_threads(folded, &threads, false).unwrap();
        let text = render_rayon_summary_text(&summary, "cycles");
        assert!(text.contains("event weight 9000"));
        assert_eq!(summary.rayon_weight, 9010);
        let balance = summary.worker_balance.unwrap();
        assert_eq!(balance.total_weight, 20);
        assert_eq!(balance.max_to_min_ratio, Some(1.0));
    }

    #[test]
    fn single_worker_omits_imbalance_ratios_and_handles_truncation_flag() {
        let folded = "rayon-0;rayon_core::registry::main_loop;app::work 100\n";
        let threads = [ThreadProfileSummary {
            pid: Some(42),
            tid: 7,
            comm: "rayon-0".to_owned(),
            samples: 10,
            weighted_samples: 100,
            first_sample_ns: None,
            last_sample_ns: None,
            cpus: vec![0],
        }];
        let summary =
            summarize_folded_rayon_with_threads(folded, &threads, true).expect("rayon summary");
        let balance = summary.worker_balance.expect("worker balance");
        assert_eq!(balance.basis, RayonWorkerBasis::ProfileThreadsByComm);
        assert_eq!(balance.worker_count, 1);
        assert_eq!(balance.max_to_min_ratio, None);
        assert_eq!(balance.max_to_mean_ratio, None);
        assert_eq!(balance.cv, None);
        assert!(balance.possibly_truncated);
        assert!(
            summary
                .caveats
                .iter()
                .any(|note| note.contains("summary thread limit"))
        );
    }
}
