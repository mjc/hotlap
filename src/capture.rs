use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::artifacts::ArtifactLayout;
#[cfg(any(test, feature = "tokio-console"))]
use crate::backends::async_runtime::AsyncTaskSummary;
use crate::backends::{ProfileCompletion, WorkloadOutcome};
use crate::cli::{PerfCallGraph, PerfEvent, ProfileKind};
use crate::manifest::{BackendName, NativeMeasurement, RunManifest};
use crate::parsers::xctrace::XctraceWeightUnit;
use crate::summary::PerfProfileSummary;

pub const CAPTURE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureRecord {
    pub schema_version: u32,
    pub capture_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub platform: String,
    pub started_at_unix_ms: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_unix_ms: Option<u128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
    #[serde(default)]
    pub record_target: String,
    #[serde(default)]
    pub series: Vec<MeasurementSeries>,
    #[serde(default)]
    pub diagnostics: Vec<String>,
    /// Typed projection of the original single-source manifest retained when
    /// converted from legacy `run.json` (unknown fields/variants are not preserved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_manifest: Option<RunManifest>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeasurementSeries {
    pub id: String,
    pub quantity: MeasurementQuantity,
    pub unit: MeasurementUnit,
    pub method: CollectionMethod,
    pub source: CollectorSource,
    pub window: TimeWindow,
    pub clock: ClockDomain,
    pub process: ProcessLifetime,
    pub execution_unit: ExecutionUnit,
    pub stack: StackInfo,
    pub uncertainty: Uncertainty,
    pub coverage: CoverageInfo,
    #[serde(default)]
    pub raw_refs: Vec<RawRecordRef>,
    #[serde(default)]
    pub observations: Vec<SeriesObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beam: Option<crate::beam::capture::BeamSeriesMeta>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementQuantity {
    CpuTime,
    WallTime,
    OffCpuWait,
    TaskBusyTime,
    TaskScheduledWait,
    AllocationBytes,
    AllocationCount,
    RetainedBytes,
    Reductions,
    MailboxDepth,
    GcCount,
    GcWords,
    VmMemoryBytes,
    RefcBinaryBytes,
    SyscallTime,
    SyscallCount,
    CpuCycles,
    SampleCount,
    Unknown,
}

impl MeasurementQuantity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CpuTime => "cpu_time",
            Self::WallTime => "wall_time",
            Self::OffCpuWait => "off_cpu_wait",
            Self::TaskBusyTime => "task_busy_time",
            Self::TaskScheduledWait => "task_scheduled_wait",
            Self::AllocationBytes => "allocation_bytes",
            Self::AllocationCount => "allocation_count",
            Self::RetainedBytes => "retained_bytes",
            Self::Reductions => "reductions",
            Self::MailboxDepth => "mailbox_depth",
            Self::GcCount => "gc_count",
            Self::GcWords => "gc_words",
            Self::VmMemoryBytes => "vm_memory_bytes",
            Self::RefcBinaryBytes => "refc_binary_bytes",
            Self::SyscallTime => "syscall_time",
            Self::SyscallCount => "syscall_count",
            Self::CpuCycles => "cpu_cycles",
            Self::SampleCount => "sample_count",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasurementUnit {
    Nanoseconds,
    Microseconds,
    Milliseconds,
    Seconds,
    Bytes,
    Words,
    Reductions,
    Count,
    Cycles,
    Samples,
    Unknown,
}

impl MeasurementUnit {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nanoseconds => "nanoseconds",
            Self::Microseconds => "microseconds",
            Self::Milliseconds => "milliseconds",
            Self::Seconds => "seconds",
            Self::Bytes => "bytes",
            Self::Words => "words",
            Self::Reductions => "reductions",
            Self::Count => "count",
            Self::Cycles => "cycles",
            Self::Samples => "samples",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CollectionMethod {
    Exact {
        mechanism: String,
    },
    Sampled {
        mechanism: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frequency_hz: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ns: Option<u64>,
    },
    Unknown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl CollectionMethod {
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Exact { .. } => "exact",
            Self::Sampled { .. } => "sampled",
            Self::Unknown { .. } => "unknown",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollectorSource {
    pub collector: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<BackendName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TimeWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_unix_ms: Option<u128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_unix_ms: Option<u128>,
}

impl TimeWindow {
    fn is_valid(&self) -> bool {
        let ns_ok = match (self.start_ns, self.end_ns) {
            (Some(start), Some(end)) => start <= end,
            _ => true,
        };
        let unix_ok = match (self.started_at_unix_ms, self.ended_at_unix_ms) {
            (Some(start), Some(end)) => start <= end,
            _ => true,
        };
        ns_ok && unix_ok
    }

    fn is_disjoint_from(&self, other: &Self) -> bool {
        match (self.start_ns, self.end_ns, other.start_ns, other.end_ns) {
            // Require non-degenerate half-open intervals [start, end) so two
            // identical single-point bounds [t, t] are never treated as disjoint.
            (Some(a_start), Some(a_end), Some(b_start), Some(b_end))
                if a_start < a_end && b_start < b_end =>
            {
                a_end <= b_start || b_end <= a_start
            }
            _ => false,
        }
    }

    fn matches_simultaneous_instant(&self, other: &Self) -> bool {
        matches!(
            (self.start_ns, self.end_ns, other.start_ns, other.end_ns),
            (Some(a_start), Some(a_end), Some(b_start), Some(b_end))
                if a_start == a_end && a_start == b_start && a_end == b_end
        )
    }

    fn contains(&self, other: &Self) -> bool {
        window_contains_bounds(self.start_ns, self.end_ns, other.start_ns, other.end_ns)
            && window_contains_bounds(
                self.started_at_unix_ms,
                self.ended_at_unix_ms,
                other.started_at_unix_ms,
                other.ended_at_unix_ms,
            )
    }
}

fn window_contains_bounds<T: Ord + Copy>(
    enclosing_start: Option<T>,
    enclosing_end: Option<T>,
    obs_start: Option<T>,
    obs_end: Option<T>,
) -> bool {
    let is_point = obs_start.is_some() && obs_start == obs_end;
    let non_degenerate = matches!((enclosing_start, enclosing_end), (Some(s), Some(e)) if s < e);
    if let Some(os) = obs_start {
        if enclosing_start.is_some_and(|s| os < s) {
            return false;
        }
        if let Some(e) = enclosing_end {
            if is_point && non_degenerate {
                if os >= e {
                    return false;
                }
            } else if os > e {
                return false;
            }
        }
    }
    if let Some(oe) = obs_end {
        if enclosing_start.is_some_and(|s| oe < s) {
            return false;
        }
        if enclosing_end.is_some_and(|e| oe > e) {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClockDomain {
    Monotonic {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    WallUnixMs,
    DeviceTicks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Unknown,
}

impl ClockDomain {
    pub(crate) fn is_comparable_monotonic(&self) -> bool {
        matches!(self, Self::Monotonic { source: Some(source) } if !source.trim().is_empty())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessLifetime {
    /// Stable process identity across spawn/exec/PID reuse when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ppid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
}

impl ProcessLifetime {
    fn is_valid(&self) -> bool {
        match (self.start_ns, self.exit_ns) {
            (Some(start), Some(exit)) => start <= exit,
            _ => true,
        }
    }

    fn is_disjoint_from(&self, other: &Self) -> bool {
        match (
            non_empty_trimmed(self.lifetime_id.as_deref()),
            non_empty_trimmed(other.lifetime_id.as_deref()),
        ) {
            (Some(left), Some(right)) => left != right,
            _ => false,
        }
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionUnit {
    ProcessWide,
    OsThread {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tid: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    AsyncTask {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    RuntimeThread {
        runtime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    BeamProcess {
        pid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registered_name: Option<String>,
    },
    BeamScheduler {
        scheduler_class: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scheduler_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
    },
    Unknown,
}

impl ExecutionUnit {
    fn is_disjoint_from(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::OsThread { tid: Some(a), .. }, Self::OsThread { tid: Some(b), .. }) => a != b,
            (Self::AsyncTask { task_id: a, .. }, Self::AsyncTask { task_id: b, .. }) => {
                matches!(
                    (
                        non_empty_trimmed(a.as_deref()),
                        non_empty_trimmed(b.as_deref()),
                    ),
                    (Some(left), Some(right)) if left != right
                )
            }
            (
                Self::RuntimeThread {
                    runtime: r1,
                    thread_id: a,
                    ..
                },
                Self::RuntimeThread {
                    runtime: r2,
                    thread_id: b,
                    ..
                },
            ) => {
                let r1 = r1.trim();
                let r2 = r2.trim();
                !r1.is_empty()
                    && r1 == r2
                    && matches!(
                        (
                            non_empty_trimmed(a.as_deref()),
                            non_empty_trimmed(b.as_deref()),
                        ),
                        (Some(left), Some(right)) if left != right
                    )
            }
            (
                Self::BeamProcess {
                    pid: a, node: n1, ..
                },
                Self::BeamProcess {
                    pid: b, node: n2, ..
                },
            ) => n1 == n2 && a.trim() != b.trim() && !a.trim().is_empty() && !b.trim().is_empty(),
            (
                Self::BeamScheduler {
                    scheduler_class: c1,
                    scheduler_id: Some(i1),
                    node: n1,
                },
                Self::BeamScheduler {
                    scheduler_class: c2,
                    scheduler_id: Some(i2),
                    node: n2,
                },
            ) => {
                n1 == n2
                    && (!c1.trim().is_empty() && !c2.trim().is_empty() && c1.trim() != c2.trim()
                        || i1 != i2)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackCaptureMode {
    FramePointer,
    Dwarf,
    RuntimeFrames,
    None,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolizationState {
    Complete,
    Partial,
    Unsymbolized,
    NotApplicable,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StackInfo {
    pub mode: StackCaptureMode,
    pub symbolized: SymbolizationState,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Uncertainty {
    Exact,
    SampledInterval {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nominal_period: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relative_error_bound: Option<f64>,
    },
    CounterOverlap {
        note: String,
    },
    Unknown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    Complete,
    Partial,
    Unavailable,
    Unknown,
}

impl CoverageStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CoverageInfo {
    pub status: CoverageStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_records: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_records: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_frames: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_value: Option<u64>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RawRecordRef {
    pub artifact: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeriesObservation {
    pub value: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<TimeWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessLifetime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_unit: Option<ExecutionUnit>,
    #[serde(default)]
    pub stack: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_ref: Option<RawRecordRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainty: Option<Uncertainty>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CaptureValidationError {
    UnsupportedSchemaVersion {
        found: u32,
        expected: u32,
    },
    InvalidCaptureWindow,
    EmptySeriesId,
    DuplicateSeriesId {
        id: String,
    },
    InvalidWindow {
        series_id: String,
    },
    InvalidProcessLifetime {
        series_id: String,
    },
    InvalidUncertainty {
        series_id: String,
        detail: String,
    },
    UnavailableSeriesHasData {
        series_id: String,
    },
    InconsistentObservation {
        series_id: String,
        detail: String,
    },
    InconsistentCoverage {
        series_id: String,
        detail: String,
    },
    ArithmeticOverflow {
        series_id: String,
        detail: &'static str,
    },
    InvalidBeamMetadata {
        series_id: String,
        detail: &'static str,
    },
    Json(String),
}

impl fmt::Display for CaptureValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { found, expected } => {
                write!(
                    f,
                    "unsupported capture schema_version {found} (expected {expected})"
                )
            }
            Self::InvalidCaptureWindow => {
                f.write_str("capture has an inverted start/end unix timestamp window")
            }
            Self::EmptySeriesId => f.write_str("measurement series id must not be empty"),
            Self::DuplicateSeriesId { id } => write!(f, "duplicate measurement series id '{id}'"),
            Self::InvalidWindow { series_id } => {
                write!(f, "series '{series_id}' has an inverted time window")
            }
            Self::InvalidProcessLifetime { series_id } => {
                write!(f, "series '{series_id}' has an inverted process lifetime")
            }
            Self::InvalidUncertainty { series_id, detail } => {
                write!(f, "series '{series_id}' has invalid uncertainty: {detail}")
            }
            Self::UnavailableSeriesHasData { series_id } => write!(
                f,
                "series '{series_id}' is marked unavailable but carries observed/loss/total data"
            ),
            Self::InconsistentObservation { series_id, detail } => write!(
                f,
                "series '{series_id}' has observation contradicting enclosing series: {detail}"
            ),
            Self::InconsistentCoverage { series_id, detail } => write!(
                f,
                "series '{series_id}' has inconsistent coverage metadata: {detail}"
            ),
            Self::ArithmeticOverflow { series_id, detail } => {
                write!(f, "series '{series_id}' overflowed u64: {detail}")
            }
            Self::InvalidBeamMetadata { series_id, detail } => {
                write!(
                    f,
                    "series '{series_id}' has invalid BEAM metadata: {detail}"
                )
            }
            Self::Json(message) => write!(f, "invalid capture JSON: {message}"),
        }
    }
}

impl std::error::Error for CaptureValidationError {}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SeriesSum {
    pub quantity: MeasurementQuantity,
    pub unit: MeasurementUnit,
    pub method_kind: String,
    pub collector: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub total: u64,
    pub series_ids: Vec<String>,
    pub has_partial_coverage: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_records: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SumRejection {
    InvalidCapture(CaptureValidationError),
    EmptySelection,
    UnknownSeriesId {
        id: String,
    },
    DuplicateSeriesId {
        id: String,
    },
    UnknownQuantity {
        id: String,
    },
    UnknownUnit {
        id: String,
    },
    UnknownMethod {
        id: String,
    },
    NonAdditiveQuantity {
        first_id: String,
        second_id: String,
        quantity: MeasurementQuantity,
    },
    IncompatibleQuantity {
        first_id: String,
        second_id: String,
        first: MeasurementQuantity,
        second: MeasurementQuantity,
    },
    IncompatibleUnit {
        first_id: String,
        second_id: String,
        first: MeasurementUnit,
        second: MeasurementUnit,
    },
    IncompatibleMethod {
        first_id: String,
        second_id: String,
        first: &'static str,
        second: &'static str,
    },
    IncompatibleMethodParameters {
        first_id: String,
        second_id: String,
        detail: String,
    },
    IncompatibleCollector {
        first_id: String,
        second_id: String,
        first: String,
        second: String,
    },
    IncompatibleScope {
        first_id: String,
        second_id: String,
        first: Option<String>,
        second: Option<String>,
    },
    IncompatibleEvent {
        first_id: String,
        second_id: String,
        first: Option<String>,
        second: Option<String>,
    },
    IncompatibleRuntime {
        first_id: String,
        second_id: String,
        first: Option<String>,
        second: Option<String>,
    },
    IncompatibleClock {
        first_id: String,
        second_id: String,
    },
    MissingCoverageValue {
        id: String,
        status: CoverageStatus,
    },
    OverlappingOrAmbiguousPopulation {
        first_id: String,
        second_id: String,
        reason: &'static str,
    },
    ArithmeticOverflow {
        first_id: String,
        second_id: String,
    },
    DroppedRecordsOverflow {
        first_id: String,
        second_id: String,
    },
}

impl fmt::Display for SumRejection {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCapture(error) => write!(f, "invalid capture record: {error}"),
            Self::EmptySelection => f.write_str("cannot sum an empty selection of series"),
            Self::UnknownSeriesId { id } => write!(f, "unknown measurement series '{id}'"),
            Self::DuplicateSeriesId { id } => {
                write!(f, "cannot sum measurement series '{id}' more than once")
            }
            Self::UnknownQuantity { id } => {
                write!(f, "series '{id}' has unknown quantity and cannot be summed")
            }
            Self::UnknownUnit { id } => {
                write!(f, "series '{id}' has unknown unit and cannot be summed")
            }
            Self::UnknownMethod { id } => {
                write!(
                    f,
                    "series '{id}' has unknown collection method and cannot be summed"
                )
            }
            Self::NonAdditiveQuantity {
                first_id,
                second_id,
                quantity,
            } => write!(
                f,
                "cannot sum non-additive quantity '{}' across '{first_id}' and '{second_id}'",
                quantity.as_str()
            ),
            Self::IncompatibleQuantity {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum incompatible quantities: '{first_id}' ({}) vs '{second_id}' ({})",
                first.as_str(),
                second.as_str()
            ),
            Self::IncompatibleUnit {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum incompatible units: '{first_id}' ({}) vs '{second_id}' ({})",
                first.as_str(),
                second.as_str()
            ),
            Self::IncompatibleMethod {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum incompatible collection methods: '{first_id}' ({first}) vs '{second_id}' ({second})"
            ),
            Self::IncompatibleMethodParameters {
                first_id,
                second_id,
                detail,
            } => write!(
                f,
                "cannot sum incompatible collection method parameters between '{first_id}' and '{second_id}': {detail}"
            ),
            Self::IncompatibleCollector {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum across different collectors: '{first_id}' ({first}) vs '{second_id}' ({second})"
            ),
            Self::IncompatibleScope {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum across different scopes: '{first_id}' ({first:?}) vs '{second_id}' ({second:?})"
            ),
            Self::IncompatibleEvent {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum across different source events: '{first_id}' ({first:?}) vs '{second_id}' ({second:?})"
            ),
            Self::IncompatibleRuntime {
                first_id,
                second_id,
                first,
                second,
            } => write!(
                f,
                "cannot sum across different runtimes: '{first_id}' ({first:?}) vs '{second_id}' ({second:?})"
            ),
            Self::IncompatibleClock {
                first_id,
                second_id,
            } => write!(
                f,
                "cannot sum across incompatible clock domains: '{first_id}' vs '{second_id}'"
            ),
            Self::MissingCoverageValue { id, status } => write!(
                f,
                "cannot sum series '{id}' with coverage '{}' and no known total value",
                status.as_str()
            ),
            Self::OverlappingOrAmbiguousPopulation {
                first_id,
                second_id,
                reason,
            } => write!(
                f,
                "cannot sum overlapping or ambiguous populations '{first_id}' and '{second_id}': {reason}"
            ),
            Self::ArithmeticOverflow {
                first_id,
                second_id,
            } => write!(
                f,
                "sum overflowed u64 while combining '{first_id}' and '{second_id}'"
            ),
            Self::DroppedRecordsOverflow {
                first_id,
                second_id,
            } => write!(
                f,
                "dropped_records sum overflowed u64 while combining '{first_id}' and '{second_id}'"
            ),
        }
    }
}

impl std::error::Error for SumRejection {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureSummary {
    pub schema_version: u32,
    pub capture_id: String,
    pub series_count: usize,
    pub series: Vec<CaptureSeriesSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureSeriesSummary {
    pub id: String,
    pub collector: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub quantity: MeasurementQuantity,
    pub unit: MeasurementUnit,
    pub method_kind: String,
    pub coverage: CoverageStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_records: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_records: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_frames: Option<u64>,
    /// Canonical denominator shared by both JSON and CLI text output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denominator: Option<u64>,
    #[serde(default)]
    pub shares: Vec<SeriesShare>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeriesShare {
    pub label: String,
    pub value: u64,
    pub denominator: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
}

impl CaptureRecord {
    /// Converts a legacy single-source (or dual async) [`RunManifest`] into a versioned capture
    /// without fabricating unknown clock, lifetime, or coverage measurements.
    #[must_use]
    pub fn from_legacy_manifest(manifest: &RunManifest) -> Self {
        let capture_id = derive_capture_id(manifest);
        let series = legacy_manifest_series(manifest);
        Self {
            schema_version: CAPTURE_SCHEMA_VERSION,
            capture_id,
            name: manifest.name.clone(),
            command: manifest.command.clone(),
            cwd: Some(manifest.cwd.clone()),
            platform: manifest.platform.clone(),
            started_at_unix_ms: manifest.started_at_unix_ms,
            ended_at_unix_ms: manifest.ended_at_unix_ms,
            exit_status: manifest.exit_status,
            record_target: manifest.record_target.clone(),
            series,
            diagnostics: manifest.diagnostics.clone(),
            legacy_manifest: Some(manifest.clone()),
        }
    }

    /// Validates structural invariants on the capture record.
    ///
    /// # Errors
    /// Returns an error if the schema version is unsupported, series IDs are empty or duplicated,
    /// time windows or lifetimes are inverted, uncertainty bounds are invalid, or an unavailable
    /// series claims observed records or a total value.
    pub fn validate(&self) -> Result<(), CaptureValidationError> {
        if self.schema_version != CAPTURE_SCHEMA_VERSION {
            return Err(CaptureValidationError::UnsupportedSchemaVersion {
                found: self.schema_version,
                expected: CAPTURE_SCHEMA_VERSION,
            });
        }
        if let Some(ended) = self.ended_at_unix_ms
            && self.started_at_unix_ms > ended
        {
            return Err(CaptureValidationError::InvalidCaptureWindow);
        }
        let mut seen = BTreeSet::new();
        for series in &self.series {
            if series.id.trim().is_empty() {
                return Err(CaptureValidationError::EmptySeriesId);
            }
            if !seen.insert(series.id.as_str()) {
                return Err(CaptureValidationError::DuplicateSeriesId {
                    id: series.id.clone(),
                });
            }
            if !series.window.is_valid() {
                return Err(CaptureValidationError::InvalidWindow {
                    series_id: series.id.clone(),
                });
            }
            if !series.process.is_valid() {
                return Err(CaptureValidationError::InvalidProcessLifetime {
                    series_id: series.id.clone(),
                });
            }
            validate_uncertainty(&series.id, &series.uncertainty)?;
            if series.coverage.status == CoverageStatus::Unavailable
                && (series.coverage.observed_records.is_some()
                    || series.coverage.dropped_records.is_some()
                    || series.coverage.unresolved_frames.is_some()
                    || series.coverage.total_value.is_some()
                    || !series.observations.is_empty())
            {
                return Err(CaptureValidationError::UnavailableSeriesHasData {
                    series_id: series.id.clone(),
                });
            }
            if series.coverage.status == CoverageStatus::Complete
                && series.coverage.dropped_records.unwrap_or(0) > 0
            {
                return Err(CaptureValidationError::InconsistentCoverage {
                    series_id: series.id.clone(),
                    detail: "complete coverage cannot declare positive dropped_records".to_owned(),
                });
            }
            validate_beam_series_meta(series)?;
            validate_series_observations(series)?;
        }
        Ok(())
    }

    /// Serializes the validated capture record as pretty JSON with a trailing newline.
    ///
    /// # Errors
    /// Returns an error if validation or JSON serialization fails.
    pub fn to_json_pretty(&self) -> Result<String, CaptureValidationError> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map(|json| format!("{json}\n"))
            .map_err(|err| CaptureValidationError::Json(err.to_string()))
    }

    /// Parses and validates a capture record from JSON.
    ///
    /// # Errors
    /// Returns an error if JSON decoding or validation fails.
    pub fn from_json_str(input: &str) -> Result<Self, CaptureValidationError> {
        let record: Self = serde_json::from_str(input)
            .map_err(|err| CaptureValidationError::Json(err.to_string()))?;
        record.validate()?;
        Ok(record)
    }

    /// Sums totals across explicitly selected series only when units, quantities, collection
    /// methods, collectors, scopes, and clocks match and every pair is provably disjoint.
    ///
    /// # Errors
    /// Returns a [`SumRejection`] describing why the selected series cannot be summed safely.
    #[allow(clippy::too_many_lines)]
    pub fn try_sum_series(&self, series_ids: &[&str]) -> Result<SeriesSum, SumRejection> {
        self.validate().map_err(SumRejection::InvalidCapture)?;
        if series_ids.is_empty() {
            return Err(SumRejection::EmptySelection);
        }
        let mut by_id = BTreeMap::new();
        for series in &self.series {
            by_id.insert(series.id.as_str(), series);
        }
        let mut selected = Vec::with_capacity(series_ids.len());
        let mut seen = BTreeSet::new();
        for &id in series_ids {
            if !seen.insert(id) {
                return Err(SumRejection::DuplicateSeriesId { id: id.to_owned() });
            }
            let Some(&series) = by_id.get(id) else {
                return Err(SumRejection::UnknownSeriesId { id: id.to_owned() });
            };
            validate_summable_series(series)?;
            selected.push(series);
        }

        if selected.len() == 1
            && let Some(meta) = &selected[0].beam
            && meta.relabeled_jit
        {
            return Err(SumRejection::IncompatibleRuntime {
                first_id: selected[0].id.clone(),
                second_id: selected[0].id.clone(),
                first: Some(
                    crate::beam::capture::BeamAggregationRejection::RelabeledJitSample.to_string(),
                ),
                second: None,
            });
        }
        for (idx, right) in selected.iter().enumerate().skip(1) {
            for left in &selected[..idx] {
                check_pair_compatible(left, right)?;
                match left.quantity {
                    MeasurementQuantity::RetainedBytes
                    | MeasurementQuantity::MailboxDepth
                    | MeasurementQuantity::VmMemoryBytes
                    | MeasurementQuantity::RefcBinaryBytes => {
                        let simultaneous_disjoint_processes =
                            left.process.is_disjoint_from(&right.process)
                                && left.clock.is_comparable_monotonic()
                                && left.clock == right.clock
                                && left.window.matches_simultaneous_instant(&right.window);
                        if !simultaneous_disjoint_processes {
                            return Err(SumRejection::NonAdditiveQuantity {
                                first_id: left.id.clone(),
                                second_id: right.id.clone(),
                                quantity: left.quantity,
                            });
                        }
                    }
                    MeasurementQuantity::WallTime => {
                        let disjoint_elapsed_windows = left.clock.is_comparable_monotonic()
                            && left.clock == right.clock
                            && left.window.is_disjoint_from(&right.window);
                        if !disjoint_elapsed_windows {
                            return Err(SumRejection::OverlappingOrAmbiguousPopulation {
                                first_id: left.id.clone(),
                                second_id: right.id.clone(),
                                reason: "elapsed wall_time requires strictly disjoint monotonic windows",
                            });
                        }
                    }
                    _ => {}
                }
                check_pair_disjoint(left, right)?;
            }
        }

        let first = selected[0];
        let mut total = 0_u64;
        let mut has_partial_coverage = false;
        let mut dropped_records: Option<u64> = Some(0);
        for series in &selected {
            let value =
                series
                    .coverage
                    .total_value
                    .ok_or_else(|| SumRejection::MissingCoverageValue {
                        id: series.id.clone(),
                        status: series.coverage.status,
                    })?;
            total = total
                .checked_add(value)
                .ok_or_else(|| SumRejection::ArithmeticOverflow {
                    first_id: first.id.clone(),
                    second_id: series.id.clone(),
                })?;
            if series.coverage.status == CoverageStatus::Partial
                || series.coverage.dropped_records.unwrap_or(0) > 0
            {
                has_partial_coverage = true;
            }
            dropped_records = match (dropped_records, series.coverage.dropped_records) {
                (Some(acc), Some(cur)) => Some(acc.checked_add(cur).ok_or_else(|| {
                    SumRejection::DroppedRecordsOverflow {
                        first_id: first.id.clone(),
                        second_id: series.id.clone(),
                    }
                })?),
                _ => None,
            };
        }

        Ok(SeriesSum {
            quantity: first.quantity,
            unit: first.unit,
            method_kind: first.method.kind_str().to_owned(),
            collector: first.source.collector.clone(),
            scope: first.source.scope.clone(),
            total,
            series_ids: series_ids.iter().map(|&id| id.to_owned()).collect(),
            has_partial_coverage,
            dropped_records,
        })
    }

    /// Computes canonical per-series denominators and shares shared by CLI text and JSON output.
    ///
    /// # Errors
    /// Returns an error if validation fails or observation accumulation overflows `u64`.
    pub fn summarize(&self) -> Result<CaptureSummary, CaptureValidationError> {
        self.validate()?;
        let series = self
            .series
            .iter()
            .map(summarize_series)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(CaptureSummary {
            schema_version: self.schema_version,
            capture_id: self.capture_id.clone(),
            series_count: series.len(),
            series,
        })
    }
}

/// Renders a [`CaptureSummary`] for human terminal output using the exact same denominators
/// and percentages carried in the JSON representation.
#[must_use]
pub fn render_capture_summary_text(summary: &CaptureSummary) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "capture: {} (schema v{}, {} series)",
        summary.capture_id, summary.schema_version, summary.series_count
    );
    for series in &summary.series {
        let _ = writeln!(out, "series: {}", series.id);
        let scope_label = series.scope.as_deref().unwrap_or("unknown");
        let _ = writeln!(
            out,
            "  source: {} (scope: {}, method: {})",
            series.collector, scope_label, series.method_kind
        );
        let _ = writeln!(
            out,
            "  quantity: {} ({})",
            series.quantity.as_str(),
            series.unit.as_str()
        );
        let _ = writeln!(out, "  coverage: {}", series.coverage.as_str());
        match series.denominator {
            Some(denom) => {
                let _ = writeln!(out, "  denominator: {denom} {}", series.unit.as_str());
            }
            None => {
                let _ = writeln!(out, "  denominator: unknown");
            }
        }
        if let Some(observed) = series.observed_records {
            let _ = writeln!(out, "  observed_records: {observed}");
        }
        if let Some(dropped) = series.dropped_records {
            let _ = writeln!(out, "  dropped_records: {dropped}");
        }
        if let Some(unresolved) = series.unresolved_frames {
            let _ = writeln!(out, "  unresolved_frames: {unresolved}");
        }
        for share in &series.shares {
            match share.percent {
                Some(pct) => {
                    let _ = writeln!(
                        out,
                        "  share: {}: {}/{} ({pct:.2}%)",
                        share.label, share.value, share.denominator
                    );
                }
                None => {
                    let _ = writeln!(
                        out,
                        "  share: {}: {}/{} (n/a)",
                        share.label, share.value, share.denominator
                    );
                }
            }
        }
    }
    out
}

#[allow(clippy::cast_precision_loss)] // Percentages are display ratios derived from exact integer numerator/denominator.
fn summarize_series(
    series: &MeasurementSeries,
) -> Result<CaptureSeriesSummary, CaptureValidationError> {
    // Always verify aggregate observation sum fits in u64, independent of
    // whether coverage.total_value supplies an explicit denominator.
    let obs_total = if series.observations.is_empty() {
        None
    } else {
        Some(series.observations.iter().try_fold(0_u64, |acc, obs| {
            acc.checked_add(obs.value)
                .ok_or_else(|| CaptureValidationError::ArithmeticOverflow {
                    series_id: series.id.clone(),
                    detail: "observation sum overflowed while computing denominator",
                })
        })?)
    };
    let denominator = match series.coverage.status {
        CoverageStatus::Unavailable => None,
        CoverageStatus::Complete => series.coverage.total_value.or(obs_total),
        CoverageStatus::Partial | CoverageStatus::Unknown => series.coverage.total_value,
    };

    let mut shares = Vec::new();
    if let Some(denom) = denominator
        && !series.observations.is_empty()
    {
        let mut by_frame: BTreeMap<String, u64> = BTreeMap::new();
        for obs in &series.observations {
            let label = obs
                .stack
                .last()
                .map_or("(unknown stack)", String::as_str)
                .to_owned();
            let entry = by_frame.entry(label).or_insert(0);
            *entry = entry.checked_add(obs.value).ok_or_else(|| {
                CaptureValidationError::ArithmeticOverflow {
                    series_id: series.id.clone(),
                    detail: "observation sum overflowed while aggregating frame share",
                }
            })?;
        }
        shares = by_frame
            .into_iter()
            .map(|(label, value)| {
                let percent = if denom > 0 {
                    Some(100.0 * value as f64 / denom as f64)
                } else {
                    None
                };
                SeriesShare {
                    label,
                    value,
                    denominator: denom,
                    percent,
                }
            })
            .collect();
        shares.sort_by(|left, right| {
            right
                .value
                .cmp(&left.value)
                .then_with(|| left.label.cmp(&right.label))
        });
    }

    Ok(CaptureSeriesSummary {
        id: series.id.clone(),
        collector: series.source.collector.clone(),
        scope: series.source.scope.clone(),
        quantity: series.quantity,
        unit: series.unit,
        method_kind: series.method.kind_str().to_owned(),
        coverage: series.coverage.status,
        observed_records: series.coverage.observed_records,
        dropped_records: series.coverage.dropped_records,
        unresolved_frames: series.coverage.unresolved_frames,
        denominator,
        shares,
    })
}

fn validate_beam_series_meta(series: &MeasurementSeries) -> Result<(), CaptureValidationError> {
    let Some(meta) = &series.beam else {
        return Ok(());
    };
    if meta.schema_version != crate::beam::capture::BEAM_SIDECAR_SCHEMA_VERSION {
        return Err(CaptureValidationError::InvalidBeamMetadata {
            series_id: series.id.clone(),
            detail: "unsupported BEAM metadata schema_version",
        });
    }
    if meta.node.exec_incarnation.trim().is_empty() {
        return Err(CaptureValidationError::InvalidBeamMetadata {
            series_id: series.id.clone(),
            detail: "exec_incarnation must be non-empty",
        });
    }
    if meta
        .node
        .os_pid
        .zip(series.process.pid)
        .is_some_and(|(a, b)| a != b)
    {
        return Err(CaptureValidationError::InvalidBeamMetadata {
            series_id: series.id.clone(),
            detail: "beam.node.os_pid contradicts series.process.pid",
        });
    }
    if meta
        .node
        .os_start_ns
        .zip(series.process.start_ns)
        .is_some_and(|(a, b)| a != b)
    {
        return Err(CaptureValidationError::InvalidBeamMetadata {
            series_id: series.id.clone(),
            detail: "beam.node.os_start_ns contradicts series.process.start_ns",
        });
    }
    if matches!(
        series.quantity,
        MeasurementQuantity::MailboxDepth
            | MeasurementQuantity::VmMemoryBytes
            | MeasurementQuantity::RefcBinaryBytes
            | MeasurementQuantity::RetainedBytes
    ) && meta.metric_kind == crate::beam::capture::BeamMetricKind::Counter
    {
        return Err(CaptureValidationError::InvalidBeamMetadata {
            series_id: series.id.clone(),
            detail: "gauge quantity cannot carry counter metric_kind",
        });
    }
    Ok(())
}

fn validate_series_observations(series: &MeasurementSeries) -> Result<(), CaptureValidationError> {
    let mut obs_total = 0_u64;
    for obs in &series.observations {
        if let Some(window) = &obs.window {
            if !window.is_valid() {
                return Err(CaptureValidationError::InvalidWindow {
                    series_id: series.id.clone(),
                });
            }
            if !series.window.contains(window) {
                return Err(CaptureValidationError::InconsistentObservation {
                    series_id: series.id.clone(),
                    detail: "observation window falls outside enclosing series window".to_owned(),
                });
            }
        }
        if let Some(process) = &obs.process {
            if !process.is_valid() {
                return Err(CaptureValidationError::InvalidProcessLifetime {
                    series_id: series.id.clone(),
                });
            }
            validate_observation_process(&series.id, &series.process, process)?;
        }
        if let Some(unit) = &obs.execution_unit {
            validate_observation_execution_unit(&series.id, &series.execution_unit, unit)?;
        }
        if let Some(uncertainty) = &obs.uncertainty {
            validate_uncertainty(&series.id, uncertainty)?;
        }
        obs_total = obs_total.checked_add(obs.value).ok_or_else(|| {
            CaptureValidationError::ArithmeticOverflow {
                series_id: series.id.clone(),
                detail: "observation sum overflowed u64",
            }
        })?;
    }
    if let Some(declared) = series.coverage.total_value
        && !series.observations.is_empty()
        && obs_total > declared
    {
        return Err(CaptureValidationError::InconsistentCoverage {
            series_id: series.id.clone(),
            detail: format!(
                "observation sum ({obs_total}) exceeds declared total_value ({declared})"
            ),
        });
    }
    Ok(())
}

fn validate_observation_process(
    series_id: &str,
    enclosing: &ProcessLifetime,
    obs: &ProcessLifetime,
) -> Result<(), CaptureValidationError> {
    if let Some(e_id) = non_empty_trimmed(enclosing.lifetime_id.as_deref()) {
        match non_empty_trimmed(obs.lifetime_id.as_deref()) {
            Some(o_id) if o_id == e_id => {}
            Some(o_id) => {
                return Err(CaptureValidationError::InconsistentObservation {
                    series_id: series_id.to_owned(),
                    detail: format!("observation lifetime_id '{o_id}' != enclosing '{e_id}'"),
                });
            }
            None => {
                return Err(CaptureValidationError::InconsistentObservation {
                    series_id: series_id.to_owned(),
                    detail: format!(
                        "observation omits or empties lifetime_id while enclosing series specifies '{e_id}'"
                    ),
                });
            }
        }
    }
    if let (Some(e_pid), Some(o_pid)) = (enclosing.pid, obs.pid)
        && e_pid != o_pid
    {
        return Err(CaptureValidationError::InconsistentObservation {
            series_id: series_id.to_owned(),
            detail: format!("observation pid {o_pid} != enclosing {e_pid}"),
        });
    }
    Ok(())
}

fn validate_observation_execution_unit(
    series_id: &str,
    enclosing: &ExecutionUnit,
    obs: &ExecutionUnit,
) -> Result<(), CaptureValidationError> {
    let mismatch = match (enclosing, obs) {
        (ExecutionUnit::ProcessWide | ExecutionUnit::Unknown, _)
        | (ExecutionUnit::OsThread { tid: None, .. }, ExecutionUnit::OsThread { .. }) => false,
        (
            ExecutionUnit::OsThread { tid: Some(a), .. },
            ExecutionUnit::OsThread { tid: Some(b), .. },
        ) => a != b,
        (
            ExecutionUnit::AsyncTask { task_id: a, .. },
            ExecutionUnit::AsyncTask { task_id: b, .. },
        ) => match (
            non_empty_trimmed(a.as_deref()),
            non_empty_trimmed(b.as_deref()),
        ) {
            (Some(left), Some(right)) => left != right,
            (Some(_), None) => true,
            (None, _) => false,
        },
        (
            ExecutionUnit::RuntimeThread {
                runtime: r1,
                thread_id: a,
                ..
            },
            ExecutionUnit::RuntimeThread {
                runtime: r2,
                thread_id: b,
                ..
            },
        ) => {
            r1.trim() != r2.trim()
                || match (
                    non_empty_trimmed(a.as_deref()),
                    non_empty_trimmed(b.as_deref()),
                ) {
                    (Some(left), Some(right)) => left != right,
                    (Some(_), None) => true,
                    (None, _) => false,
                }
        }
        (
            ExecutionUnit::BeamProcess {
                pid: a, node: an, ..
            },
            ExecutionUnit::BeamProcess {
                pid: b, node: bn, ..
            },
        ) => a != b || an != bn,
        (
            ExecutionUnit::BeamScheduler {
                scheduler_class: ac,
                scheduler_id: ai,
                node: an,
            },
            ExecutionUnit::BeamScheduler {
                scheduler_class: bc,
                scheduler_id: bi,
                node: bn,
            },
        ) => {
            ac.trim() != bc.trim()
                || an != bn
                || match (ai, bi) {
                    (Some(left), Some(right)) => left != right,
                    (Some(_), None) => true,
                    (None, _) => false,
                }
        }
        // Specific enclosing unit cannot be widened or stripped to Unknown/ProcessWide/ID-less.
        _ => true,
    };
    if mismatch {
        return Err(CaptureValidationError::InconsistentObservation {
            series_id: series_id.to_owned(),
            detail: "observation execution_unit contradicts enclosing series execution_unit"
                .to_owned(),
        });
    }
    Ok(())
}

fn validate_uncertainty(
    series_id: &str,
    uncertainty: &Uncertainty,
) -> Result<(), CaptureValidationError> {
    if let Uncertainty::SampledInterval {
        relative_error_bound: Some(bound),
        ..
    } = uncertainty
        && (!bound.is_finite() || *bound < 0.0)
    {
        return Err(CaptureValidationError::InvalidUncertainty {
            series_id: series_id.to_owned(),
            detail: "relative_error_bound must be finite and non-negative".to_owned(),
        });
    }
    Ok(())
}

fn validate_summable_series(series: &MeasurementSeries) -> Result<(), SumRejection> {
    if series.quantity == MeasurementQuantity::Unknown {
        return Err(SumRejection::UnknownQuantity {
            id: series.id.clone(),
        });
    }
    if series.unit == MeasurementUnit::Unknown {
        return Err(SumRejection::UnknownUnit {
            id: series.id.clone(),
        });
    }
    if matches!(series.method, CollectionMethod::Unknown { .. }) {
        return Err(SumRejection::UnknownMethod {
            id: series.id.clone(),
        });
    }
    if !matches!(
        series.coverage.status,
        CoverageStatus::Complete | CoverageStatus::Partial
    ) || series.coverage.total_value.is_none()
    {
        return Err(SumRejection::MissingCoverageValue {
            id: series.id.clone(),
            status: series.coverage.status,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn check_pair_compatible(
    left: &MeasurementSeries,
    right: &MeasurementSeries,
) -> Result<(), SumRejection> {
    if left.quantity != right.quantity {
        return Err(SumRejection::IncompatibleQuantity {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.quantity,
            second: right.quantity,
        });
    }
    if left.unit != right.unit {
        return Err(SumRejection::IncompatibleUnit {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.unit,
            second: right.unit,
        });
    }
    if left.source.collector != right.source.collector {
        return Err(SumRejection::IncompatibleCollector {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.source.collector.clone(),
            second: right.source.collector.clone(),
        });
    }
    if left.source.scope != right.source.scope {
        return Err(SumRejection::IncompatibleScope {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.source.scope.clone(),
            second: right.source.scope.clone(),
        });
    }
    if left.source.event != right.source.event {
        return Err(SumRejection::IncompatibleEvent {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.source.event.clone(),
            second: right.source.event.clone(),
        });
    }
    if left.source.runtime != right.source.runtime {
        return Err(SumRejection::IncompatibleRuntime {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.source.runtime.clone(),
            second: right.source.runtime.clone(),
        });
    }
    if left.method.kind_str() != right.method.kind_str() {
        return Err(SumRejection::IncompatibleMethod {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.method.kind_str(),
            second: right.method.kind_str(),
        });
    }
    match (&left.method, &right.method) {
        (
            CollectionMethod::Exact { mechanism: left_m },
            CollectionMethod::Exact { mechanism: right_m },
        ) if left_m != right_m => {
            return Err(SumRejection::IncompatibleMethodParameters {
                first_id: left.id.clone(),
                second_id: right.id.clone(),
                detail: format!("exact mechanism '{left_m}' vs '{right_m}'"),
            });
        }
        (
            CollectionMethod::Sampled {
                mechanism: left_m,
                frequency_hz: left_f,
                interval_ns: left_i,
            },
            CollectionMethod::Sampled {
                mechanism: right_m,
                frequency_hz: right_f,
                interval_ns: right_i,
            },
        ) if left_m != right_m || left_f != right_f || left_i != right_i => {
            return Err(SumRejection::IncompatibleMethodParameters {
                first_id: left.id.clone(),
                second_id: right.id.clone(),
                detail: format!(
                    "sampled parameters '{left_m}'/{left_f:?}Hz/{left_i:?}ns vs '{right_m}'/{right_f:?}Hz/{right_i:?}ns"
                ),
            });
        }
        _ => {}
    }
    if left.clock != right.clock {
        return Err(SumRejection::IncompatibleClock {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
        });
    }
    let requires_vm = |series: &MeasurementSeries| {
        series.beam.is_some()
            || matches!(
                series.execution_unit,
                ExecutionUnit::BeamProcess { .. } | ExecutionUnit::BeamScheduler { .. }
            )
            || matches!(
                series.quantity,
                MeasurementQuantity::Reductions
                    | MeasurementQuantity::MailboxDepth
                    | MeasurementQuantity::GcCount
                    | MeasurementQuantity::GcWords
                    | MeasurementQuantity::VmMemoryBytes
                    | MeasurementQuantity::RefcBinaryBytes
            )
            || series
                .source
                .runtime
                .as_deref()
                .is_some_and(|r| r.trim().eq_ignore_ascii_case("beam"))
    };
    if (requires_vm(left) || requires_vm(right)) && (left.beam.is_none() || right.beam.is_none()) {
        return Err(SumRejection::IncompatibleRuntime {
            first_id: left.id.clone(),
            second_id: right.id.clone(),
            first: left.beam.as_ref().map(|meta| meta.runtime_source.clone()),
            second: right.beam.as_ref().map(|meta| meta.runtime_source.clone()),
        });
    }
    if let (Some(b1), Some(b2)) = (&left.beam, &right.beam)
        && let Err(err) = crate::beam::capture::check_beam_pair_compatible(b1, b2)
    {
        return match err {
            crate::beam::capture::BeamAggregationRejection::NonAdditiveGauge => {
                Err(SumRejection::NonAdditiveQuantity {
                    first_id: left.id.clone(),
                    second_id: right.id.clone(),
                    quantity: left.quantity,
                })
            }
            other => Err(SumRejection::IncompatibleRuntime {
                first_id: left.id.clone(),
                second_id: right.id.clone(),
                first: Some(other.to_string()),
                second: None,
            }),
        };
    }
    Ok(())
}

fn check_pair_disjoint(
    left: &MeasurementSeries,
    right: &MeasurementSeries,
) -> Result<(), SumRejection> {
    if left.process.is_disjoint_from(&right.process) {
        return Ok(());
    }
    if left.execution_unit.is_disjoint_from(&right.execution_unit) {
        return Ok(());
    }
    if left.clock.is_comparable_monotonic()
        && left.clock == right.clock
        && left.window.is_disjoint_from(&right.window)
    {
        return Ok(());
    }
    let reason = if !left.clock.is_comparable_monotonic() {
        "clock domain is not a named comparable monotonic clock and process/execution identities are not provably disjoint"
    } else if left.window.start_ns.is_none()
        || left.window.end_ns.is_none()
        || right.window.start_ns.is_none()
        || right.window.end_ns.is_none()
    {
        "monotonic time windows are incomplete and process/execution identities are not provably disjoint"
    } else {
        "time windows overlap on the same or ambiguous process/execution population"
    };
    Err(SumRejection::OverlappingOrAmbiguousPopulation {
        first_id: left.id.clone(),
        second_id: right.id.clone(),
        reason,
    })
}

fn derive_capture_id(manifest: &RunManifest) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(manifest.started_at_unix_ms.to_le_bytes().as_slice());
    hasher.update(backend_str(manifest.actual_backend).as_bytes());
    hasher.update(b"\0");
    hasher.update(manifest.record_target.as_bytes());
    for arg in &manifest.command {
        hasher.update(b"\0");
        hasher.update(arg.as_bytes());
    }
    let hex = hasher.finalize().to_hex();
    format!("cap-{}", &hex.as_str()[..16])
}

fn backend_str(backend: BackendName) -> &'static str {
    match backend {
        BackendName::Fake => "fake",
        BackendName::LinuxPerf => "linux_perf",
        BackendName::MacosXctrace => "macos_xctrace",
        BackendName::MacosMallocHistory => "macos_malloc_history",
        BackendName::Heaptrack => "heaptrack",
        BackendName::Strace => "strace",
        BackendName::Offcpu => "offcpu",
        BackendName::Hstl => "hstl",
        BackendName::TokioConsole => "tokio_console",
    }
}

fn completion_coverage_status(completion: ProfileCompletion) -> CoverageStatus {
    match completion.workload {
        WorkloadOutcome::DurationLimited | WorkloadOutcome::Interrupted => CoverageStatus::Partial,
        WorkloadOutcome::Incomplete => CoverageStatus::Unavailable,
        WorkloadOutcome::Completed(_) | WorkloadOutcome::Unobserved => CoverageStatus::Unknown,
    }
}

fn legacy_raw_refs(manifest: &RunManifest) -> Vec<RawRecordRef> {
    manifest
        .artifacts
        .iter()
        .map(|artifact| RawRecordRef {
            artifact: artifact.clone(),
            record_id: None,
            offset: None,
            line: None,
            format: None,
        })
        .collect()
}

fn first_tool_version(manifest: &RunManifest, name: &str) -> Option<String> {
    manifest
        .tool_versions
        .iter()
        .find(|tool| tool.name == name)
        .and_then(|tool| tool.version.clone())
}

fn legacy_manifest_series(manifest: &RunManifest) -> Vec<MeasurementSeries> {
    let window = TimeWindow {
        start_ns: None,
        end_ns: None,
        started_at_unix_ms: Some(manifest.started_at_unix_ms),
        ended_at_unix_ms: manifest.ended_at_unix_ms,
    };
    let process = ProcessLifetime {
        lifetime_id: None,
        pid: None,
        ppid: None,
        executable: manifest.command.first().cloned(),
        start_ns: None,
        exit_ns: None,
        // Legacy run.json cannot distinguish recorder exit from workload exit.
        exit_status: None,
    };
    let raw_refs = legacy_raw_refs(manifest);

    match &manifest.measurement {
        Some(NativeMeasurement::Perf {
            frequency,
            event,
            call_graph,
        }) => vec![legacy_perf_series(
            manifest,
            *frequency,
            *event,
            *call_graph,
            window,
            process,
            raw_refs,
        )],
        Some(NativeMeasurement::Xctrace {
            template,
            weight_unit,
        }) => vec![legacy_xctrace_series(
            manifest,
            template,
            *weight_unit,
            window,
            process,
            raw_refs,
        )],
        Some(NativeMeasurement::AsyncRuntime {
            runtime,
            collector,
            scope,
            unit,
            method,
            dual_completion,
        }) => legacy_async_series(
            manifest,
            runtime,
            collector,
            scope,
            unit,
            method,
            *dual_completion,
            window,
            process,
            raw_refs,
        ),
        None => vec![legacy_fallback_series(manifest, window, process, raw_refs)],
    }
}

fn legacy_perf_series(
    manifest: &RunManifest,
    frequency: u32,
    event: PerfEvent,
    call_graph: PerfCallGraph,
    window: TimeWindow,
    process: ProcessLifetime,
    raw_refs: Vec<RawRecordRef>,
) -> MeasurementSeries {
    let quantity = match event {
        PerfEvent::Cycles => MeasurementQuantity::CpuCycles,
        PerfEvent::CpuClock | PerfEvent::TaskClock => MeasurementQuantity::CpuTime,
        PerfEvent::Default => MeasurementQuantity::Unknown,
    };
    let stack_mode = match call_graph {
        PerfCallGraph::Fp => StackCaptureMode::FramePointer,
        PerfCallGraph::Dwarf => StackCaptureMode::Dwarf,
    };
    MeasurementSeries {
        id: "linux_perf".to_owned(),
        quantity,
        unit: match event {
            PerfEvent::Cycles => MeasurementUnit::Cycles,
            PerfEvent::CpuClock | PerfEvent::TaskClock => MeasurementUnit::Nanoseconds,
            PerfEvent::Default => MeasurementUnit::Unknown,
        },
        method: CollectionMethod::Sampled {
            mechanism: "perf_event".to_owned(),
            frequency_hz: Some(frequency),
            interval_ns: None,
        },
        source: CollectorSource {
            collector: "linux_perf".to_owned(),
            backend: Some(manifest.actual_backend),
            runtime: None,
            scope: Some(if manifest.profile_kind == ProfileKind::Async {
                crate::backends::ASYNC_OS_THREADS_SCOPE.to_owned()
            } else {
                profile_kind_scope(manifest.profile_kind).to_owned()
            }),
            event: Some(event.to_string()),
            tool_version: first_tool_version(manifest, "perf"),
        },
        window,
        clock: ClockDomain::Unknown,
        process,
        execution_unit: ExecutionUnit::Unknown,
        stack: StackInfo {
            mode: stack_mode,
            symbolized: if manifest.requested_controls.symbols {
                SymbolizationState::Unknown
            } else {
                SymbolizationState::Unsymbolized
            },
            notes: vec![
                "imported from legacy run.json without clock, lifetime_id, or sample totals"
                    .to_owned(),
            ],
        },
        uncertainty: Uncertainty::SampledInterval {
            nominal_period: None,
            relative_error_bound: None,
        },
        coverage: CoverageInfo {
            status: CoverageStatus::Unknown,
            observed_records: None,
            dropped_records: None,
            unresolved_frames: None,
            total_value: None,
            notes: vec!["legacy run.json does not carry sample counts or loss counters".to_owned()],
        },
        raw_refs,
        observations: Vec::new(),
        beam: None,
    }
}

fn xctrace_semantics(
    profile_kind: ProfileKind,
    template: &str,
    weight_unit: XctraceWeightUnit,
) -> (
    MeasurementQuantity,
    CollectionMethod,
    Uncertainty,
    Option<String>,
) {
    match (profile_kind, template) {
        (ProfileKind::Cpu, "CPU Profiler" | "Time Profiler") => (
            match weight_unit {
                XctraceWeightUnit::Nanoseconds => MeasurementQuantity::CpuTime,
                XctraceWeightUnit::Cycles => MeasurementQuantity::CpuCycles,
            },
            CollectionMethod::Sampled {
                mechanism: format!("xctrace:{template}"),
                frequency_hz: None,
                interval_ns: None,
            },
            Uncertainty::SampledInterval {
                nominal_period: None,
                relative_error_bound: None,
            },
            None,
        ),
        (ProfileKind::Latency, "System Trace") => (
            match weight_unit {
                XctraceWeightUnit::Nanoseconds => MeasurementQuantity::SyscallTime,
                XctraceWeightUnit::Cycles => MeasurementQuantity::Unknown,
            },
            CollectionMethod::Exact {
                mechanism: format!("xctrace:{template}"),
            },
            Uncertainty::Unknown {
                reason: Some(
                    "legacy xctrace System Trace run.json does not record export drop counts"
                        .to_owned(),
                ),
            },
            None,
        ),
        (ProfileKind::Offcpu, "System Trace") => (
            match weight_unit {
                XctraceWeightUnit::Nanoseconds => MeasurementQuantity::OffCpuWait,
                XctraceWeightUnit::Cycles => MeasurementQuantity::Unknown,
            },
            CollectionMethod::Exact {
                mechanism: format!("xctrace:{template}"),
            },
            Uncertainty::Unknown {
                reason: Some(
                    "legacy xctrace System Trace run.json does not record scheduler drop counts"
                        .to_owned(),
                ),
            },
            None,
        ),
        (ProfileKind::Async, "System Trace") => (
            match weight_unit {
                XctraceWeightUnit::Nanoseconds => MeasurementQuantity::OffCpuWait,
                XctraceWeightUnit::Cycles => MeasurementQuantity::Unknown,
            },
            CollectionMethod::Exact {
                mechanism: format!("xctrace:{template}"),
            },
            Uncertainty::Unknown {
                reason: Some(
                    "legacy xctrace async fallback records OS worker-thread scheduling and waits only"
                        .to_owned(),
                ),
            },
            Some("measures OS worker-thread scheduling and waits only; individual tasks are not attributed".to_owned()),
        ),
        _ => (
            MeasurementQuantity::Unknown,
            CollectionMethod::Unknown {
                reason: Some(format!(
                    "unrecognized legacy xctrace profile_kind/template pair: {}/{template}",
                    profile_kind_scope(profile_kind)
                )),
            },
            Uncertainty::Unknown {
                reason: Some(
                    "legacy xctrace profile_kind/template pair does not establish measurement semantics"
                        .to_owned(),
                ),
            },
            None,
        ),
    }
}

fn legacy_xctrace_series(
    manifest: &RunManifest,
    template: &str,
    weight_unit: XctraceWeightUnit,
    window: TimeWindow,
    process: ProcessLifetime,
    raw_refs: Vec<RawRecordRef>,
) -> MeasurementSeries {
    let unit = match weight_unit {
        XctraceWeightUnit::Nanoseconds => MeasurementUnit::Nanoseconds,
        XctraceWeightUnit::Cycles => MeasurementUnit::Cycles,
    };
    let (quantity, method, uncertainty, extra_note) =
        xctrace_semantics(manifest.profile_kind, template, weight_unit);
    let mut stack_notes = vec![
        "imported from legacy run.json without clock, lifetime_id, or sample totals".to_owned(),
    ];
    if let Some(note) = extra_note {
        stack_notes.push(note);
    }
    MeasurementSeries {
        id: "macos_xctrace".to_owned(),
        quantity,
        unit,
        method,
        source: CollectorSource {
            collector: "macos_xctrace".to_owned(),
            backend: Some(manifest.actual_backend),
            runtime: None,
            scope: Some(if manifest.profile_kind == ProfileKind::Async {
                crate::backends::ASYNC_OS_THREADS_SCOPE.to_owned()
            } else {
                profile_kind_scope(manifest.profile_kind).to_owned()
            }),
            event: Some(template.to_owned()),
            tool_version: first_tool_version(manifest, "xctrace"),
        },
        window,
        clock: ClockDomain::Unknown,
        process,
        execution_unit: ExecutionUnit::Unknown,
        stack: StackInfo {
            mode: StackCaptureMode::Unknown,
            symbolized: SymbolizationState::Unknown,
            notes: stack_notes,
        },
        uncertainty,
        coverage: CoverageInfo {
            status: CoverageStatus::Unknown,
            observed_records: None,
            dropped_records: None,
            unresolved_frames: None,
            total_value: None,
            notes: vec!["legacy run.json does not carry sample counts".to_owned()],
        },
        raw_refs,
        observations: Vec::new(),
        beam: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn legacy_async_series(
    manifest: &RunManifest,
    runtime: &str,
    collector: &str,
    scope: &str,
    unit: &str,
    method: &str,
    dual_completion: Option<crate::manifest::DualCompletion>,
    window: TimeWindow,
    process: ProcessLifetime,
    raw_refs: Vec<RawRecordRef>,
) -> Vec<MeasurementSeries> {
    let parsed_unit = match unit {
        "nanoseconds" | "ns" => MeasurementUnit::Nanoseconds,
        "microseconds" | "us" => MeasurementUnit::Microseconds,
        "milliseconds" | "ms" => MeasurementUnit::Milliseconds,
        "seconds" | "s" => MeasurementUnit::Seconds,
        "samples" => MeasurementUnit::Samples,
        "cycles" => MeasurementUnit::Cycles,
        _ => MeasurementUnit::Unknown,
    };
    let task_id = if scope.trim().is_empty() {
        "tasks".to_owned()
    } else {
        scope.to_owned()
    };
    let normalized_scope = (!scope.trim().is_empty()).then(|| scope.to_owned());
    let os_id = if task_id == "os_threads" {
        "os_threads_companion".to_owned()
    } else {
        "os_threads".to_owned()
    };
    let task_status = dual_completion.map_or(CoverageStatus::Unknown, |d| {
        completion_coverage_status(d.tasks)
    });
    let mut series = vec![MeasurementSeries {
        id: task_id,
        quantity: MeasurementQuantity::Unknown,
        unit: parsed_unit,
        method: CollectionMethod::Exact {
            mechanism: method.to_owned(),
        },
        source: CollectorSource {
            collector: collector.to_owned(),
            backend: Some(manifest.actual_backend),
            runtime: Some(runtime.to_owned()),
            scope: normalized_scope,
            event: None,
            tool_version: None,
        },
        window: window.clone(),
        clock: ClockDomain::Unknown,
        process: process.clone(),
        execution_unit: ExecutionUnit::Unknown,
        stack: StackInfo {
            mode: StackCaptureMode::RuntimeFrames,
            symbolized: SymbolizationState::Unknown,
            notes: vec![
                "imported from legacy run.json; task and OS-thread lanes must not be summed"
                    .to_owned(),
            ],
        },
        uncertainty: Uncertainty::Unknown {
            reason: Some(
                "legacy run.json does not quantify task collector loss or clock skew".to_owned(),
            ),
        },
        coverage: CoverageInfo {
            status: task_status,
            observed_records: None,
            dropped_records: None,
            unresolved_frames: None,
            total_value: None,
            notes: vec!["legacy run.json does not carry per-series totals".to_owned()],
        },
        raw_refs: raw_refs.clone(),
        observations: Vec::new(),
        beam: None,
    }];
    if let Some(dual) = dual_completion {
        series.push(legacy_os_threads_companion(
            os_id,
            dual.os_threads,
            window,
            process,
            raw_refs,
        ));
    }
    series
}

fn legacy_os_threads_companion(
    id: String,
    completion: ProfileCompletion,
    window: TimeWindow,
    process: ProcessLifetime,
    raw_refs: Vec<RawRecordRef>,
) -> MeasurementSeries {
    MeasurementSeries {
        id,
        quantity: MeasurementQuantity::Unknown,
        unit: MeasurementUnit::Unknown,
        method: CollectionMethod::Unknown {
            reason: Some(
                "dual legacy run.json does not inline OS-thread collector settings".to_owned(),
            ),
        },
        source: CollectorSource {
            collector: "os_threads".to_owned(),
            backend: None,
            runtime: None,
            scope: Some("os_threads".to_owned()),
            event: None,
            tool_version: None,
        },
        window,
        clock: ClockDomain::Unknown,
        process,
        execution_unit: ExecutionUnit::ProcessWide,
        stack: StackInfo {
            mode: StackCaptureMode::Unknown,
            symbolized: SymbolizationState::Unknown,
            notes: vec!["companion OS-thread lane in legacy dual capture".to_owned()],
        },
        uncertainty: Uncertainty::Unknown {
            reason: Some("OS-thread lane summary lives in a separate artifact".to_owned()),
        },
        coverage: CoverageInfo {
            status: completion_coverage_status(completion),
            observed_records: None,
            dropped_records: None,
            unresolved_frames: None,
            total_value: None,
            notes: vec!["legacy dual run.json does not carry OS-thread totals".to_owned()],
        },
        raw_refs,
        observations: Vec::new(),
        beam: None,
    }
}

fn legacy_fallback_series(
    manifest: &RunManifest,
    window: TimeWindow,
    process: ProcessLifetime,
    raw_refs: Vec<RawRecordRef>,
) -> MeasurementSeries {
    let (quantity, unit, method) = match manifest.actual_backend {
        BackendName::Strace => (
            MeasurementQuantity::SyscallTime,
            MeasurementUnit::Seconds,
            CollectionMethod::Exact {
                mechanism: "strace".to_owned(),
            },
        ),
        BackendName::Heaptrack => (
            MeasurementQuantity::AllocationBytes,
            MeasurementUnit::Bytes,
            CollectionMethod::Exact {
                mechanism: "heaptrack".to_owned(),
            },
        ),
        BackendName::MacosMallocHistory => (
            MeasurementQuantity::AllocationBytes,
            MeasurementUnit::Bytes,
            CollectionMethod::Exact {
                mechanism: "malloc_history".to_owned(),
            },
        ),
        BackendName::Offcpu => (
            MeasurementQuantity::OffCpuWait,
            MeasurementUnit::Unknown,
            CollectionMethod::Unknown {
                reason: Some(
                    "legacy run.json does not distinguish exact tracepoint vs sampled offcpu"
                        .to_owned(),
                ),
            },
        ),
        _ => (
            MeasurementQuantity::Unknown,
            MeasurementUnit::Unknown,
            CollectionMethod::Unknown {
                reason: Some("legacy run.json does not specify measurement semantics".to_owned()),
            },
        ),
    };
    MeasurementSeries {
        id: backend_str(manifest.actual_backend).to_owned(),
        quantity,
        unit,
        method,
        source: CollectorSource {
            collector: backend_str(manifest.actual_backend).to_owned(),
            backend: Some(manifest.actual_backend),
            runtime: None,
            scope: Some(if manifest.profile_kind == ProfileKind::Async {
                crate::backends::ASYNC_OS_THREADS_SCOPE.to_owned()
            } else {
                profile_kind_scope(manifest.profile_kind).to_owned()
            }),
            event: None,
            tool_version: manifest
                .tool_versions
                .first()
                .and_then(|tool| tool.version.clone()),
        },
        window,
        clock: ClockDomain::Unknown,
        process,
        execution_unit: ExecutionUnit::Unknown,
        stack: StackInfo {
            mode: StackCaptureMode::Unknown,
            symbolized: SymbolizationState::Unknown,
            notes: vec!["imported from legacy run.json".to_owned()],
        },
        uncertainty: Uncertainty::Unknown {
            reason: Some("legacy run.json does not record measurement uncertainty".to_owned()),
        },
        coverage: CoverageInfo {
            status: CoverageStatus::Unknown,
            observed_records: None,
            dropped_records: None,
            unresolved_frames: None,
            total_value: None,
            notes: vec!["legacy run.json does not carry per-series totals".to_owned()],
        },
        raw_refs,
        observations: Vec::new(),
        beam: None,
    }
}

fn profile_kind_scope(kind: ProfileKind) -> &'static str {
    match kind {
        ProfileKind::Cpu => "cpu",
        ProfileKind::Memory => "memory",
        ProfileKind::Offcpu => "offcpu",
        ProfileKind::Latency => "latency",
        ProfileKind::Async => "async",
    }
}

/// Real per-capture metadata gathered while summarizing an xctrace export.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct XctraceCaptureStats {
    pub beam_image: bool,
    pub pid: u32,
    pub observed_records: Option<u64>,
    pub total_value: Option<u64>,
    pub missing_stacks: Option<u64>,
    pub first_sample_ns: Option<u64>,
    pub last_sample_ns: Option<u64>,
    pub samples_fallback: bool,
    pub blocked_unit: Option<&'static str>,
    pub syscall_total_seconds: Option<f64>,
    pub syscall_total_ns: Option<u64>,
    pub blocked_attributed_ns: Option<u64>,
    pub blocked_unattributed_ns: Option<u64>,
    pub blocked_attributed_intervals: Option<usize>,
    pub blocked_unattributed_intervals: Option<usize>,
    pub blocked_conflicting_state_intervals: usize,
    pub blocked_conflicting_stack_intervals: usize,
    pub blocked_duplicate_collisions: usize,
}

impl CaptureRecord {
    /// Adds `capture.json` to a run manifest's artifact list without mutating
    /// `ArtifactLayout::standard_manifest_artifacts`.
    pub(crate) fn record_artifact(manifest: &mut RunManifest, layout: &ArtifactLayout) {
        let path = layout.capture_json();
        if !manifest.artifacts.contains(&path) {
            manifest.artifacts.push(path);
        }
    }

    /// Validates and writes this capture record atomically via a temporary file
    /// in the destination directory and rename.
    ///
    /// # Errors
    /// Returns an error if validation, serialization, temporary file creation,
    /// write, or rename fails.
    pub fn write_to_path(&self, path: &Path) -> std::io::Result<()> {
        self.validate()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        write_atomic(path, format!("{json}\n").as_bytes())
    }

    /// Publishes `capture.json` atomically before updating `run.json`, ensuring
    /// the manifest never advertises an unvalidated, missing, or truncated capture.
    ///
    /// # Errors
    /// Returns an error if validation, serialization, or either atomic write fails.
    pub(crate) fn publish_manifest_and_capture(
        &self,
        layout: &ArtifactLayout,
        manifest: &mut RunManifest,
    ) -> std::io::Result<()> {
        let mut updated_manifest = manifest.clone();
        updated_manifest.command = crate::beam::detect::redact_argv(&updated_manifest.command);
        updated_manifest.diagnostics = updated_manifest
            .diagnostics
            .iter()
            .map(|d| crate::beam::detect::redact_diagnostic(d))
            .collect();
        updated_manifest.fallback_reason = updated_manifest
            .fallback_reason
            .as_deref()
            .map(crate::beam::detect::redact_diagnostic);
        Self::record_artifact(&mut updated_manifest, layout);
        if layout.command_txt().is_file()
            && let Ok(raw_cmd) = std::fs::read_to_string(layout.command_txt())
        {
            let trimmed = raw_cmd.trim_end_matches('\n');
            let redacted_cmd = if !updated_manifest.command.is_empty()
                && (trimmed == manifest.command.join(" ")
                    || trimmed == updated_manifest.command.join(" "))
            {
                format!("{}\n", updated_manifest.command.join(" "))
            } else {
                crate::beam::detect::redact_lines(&raw_cmd)
            };
            if redacted_cmd != raw_cmd {
                write_atomic(&layout.command_txt(), redacted_cmd.as_bytes())?;
            }
        }
        let mut updated_record = self.clone();
        updated_record.command = crate::beam::detect::redact_argv(&updated_record.command);
        updated_record.diagnostics = updated_record
            .diagnostics
            .iter()
            .map(|d| crate::beam::detect::redact_diagnostic(d))
            .collect();
        updated_record.legacy_manifest = Some(updated_manifest.clone());
        let manifest_json = serde_json::to_string_pretty(&updated_manifest)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        updated_record.write_to_path(&layout.capture_json())?;
        write_atomic(&layout.run_json(), manifest_json.as_bytes())?;
        *manifest = updated_manifest;
        Ok(())
    }

    /// Reads and validates a capture record from disk.
    ///
    /// # Errors
    /// Returns an error if reading, JSON parsing, or structural validation fails.
    pub fn read_from_path(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_json_str(&text)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    /// Builds a capture record from a live `linux_perf` run without summing
    /// overlapping perf loss counters or inventing synthetic lifetime IDs.
    #[must_use]
    pub(crate) fn from_linux_perf(
        manifest: &RunManifest,
        profile: &PerfProfileSummary,
        target_pid: Option<u32>,
        completion: ProfileCompletion,
        recorder_failed: bool,
    ) -> Self {
        let mut record = live_record_from_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            series.raw_refs = live_raw_refs(manifest);
            // Sample extrema are observed bounds, not exclusive half-open capture windows,
            // and perf sample clocks do not carry a verified shared origin across captures.
            series.window.start_ns = None;
            series.window.end_ns = None;
            series.clock = ClockDomain::Unknown;
            series.process.pid = target_pid;
            series.process.lifetime_id = None;
            series.process.exit_status = completion.workload.exit_status();
            series.coverage.observed_records =
                Some(u64::try_from(profile.total_samples).unwrap_or(u64::MAX));
            series.coverage.total_value = Some(profile.weighted_samples);
            series.coverage.notes.clear();
            if let (Some(first), Some(last)) = (
                profile.timeline.first_sample_ns,
                profile.timeline.last_sample_ns,
            ) {
                series.coverage.notes.push(format!(
                    "observed_sample_min_ns={first} observed_sample_max_ns={last} untimed_samples={} (clock origin unverified)",
                    profile.timeline.untimed_samples
                ));
            }
            let any_loss =
                profile.lost_records > 0 || profile.lost_samples > 0 || profile.dropped_samples > 0;
            let interrupted = !is_complete_capture(completion);
            if any_loss {
                series.coverage.status = CoverageStatus::Partial;
                series.coverage.dropped_records = None;
                let note = format!(
                    "perf loss counters may overlap (not unique physical-loss totals): PERF_RECORD_LOST={}, non-BPF LOST_SAMPLES={}, BPF LOST_SAMPLES={}",
                    profile.lost_records, profile.lost_samples, profile.dropped_samples
                );
                series.uncertainty = Uncertainty::CounterOverlap { note: note.clone() };
                series.coverage.notes.push(note);
            } else if recorder_failed || interrupted {
                series.coverage.status = CoverageStatus::Partial;
                series.coverage.dropped_records = None;
                series.coverage.notes.push(
                    "recorder exited nonzero or was interrupted before normal completion"
                        .to_owned(),
                );
            } else {
                series.coverage.status = CoverageStatus::Complete;
                series.coverage.dropped_records = Some(0);
            }
        }
        record
    }

    /// Builds a capture record from a live `macos_xctrace` export.
    #[must_use]
    pub(crate) fn from_xctrace(
        manifest: &RunManifest,
        stats: &XctraceCaptureStats,
        completion: ProfileCompletion,
    ) -> Self {
        let mut record = live_record_from_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            series.raw_refs = live_raw_refs(manifest);
            series.process.pid = Some(stats.pid);
            series.process.lifetime_id = None;
            series.process.exit_status = completion.workload.exit_status();
            series.window.start_ns = None;
            series.window.end_ns = None;
            series.clock = ClockDomain::Unknown;
            series.coverage.notes.clear();
            if let (Some(first), Some(last)) = (stats.first_sample_ns, stats.last_sample_ns) {
                series.coverage.notes.push(format!(
                    "observed_sample_min_ns={first} observed_sample_max_ns={last} (clock origin unverified)"
                ));
            }
            if stats.samples_fallback || stats.blocked_unit == Some("samples") {
                series.quantity = MeasurementQuantity::SampleCount;
                series.unit = MeasurementUnit::Samples;
                series
                    .coverage
                    .notes
                    .push("fractional xctrace weights fell back to sample counts".to_owned());
            } else if manifest.profile_kind == ProfileKind::Latency {
                series.quantity = MeasurementQuantity::SyscallCount;
                series.unit = MeasurementUnit::Count;
                if let Some(total_ns) = stats.syscall_total_ns {
                    series
                        .coverage
                        .notes
                        .push(format!("total_duration_ns={total_ns}"));
                }
                if let Some(seconds) = stats.syscall_total_seconds {
                    series
                        .coverage
                        .notes
                        .push(format!("total_seconds={seconds:.9}"));
                }
            }
            if let Some(attributed) = stats.blocked_attributed_ns {
                series
                    .coverage
                    .notes
                    .push(format!("blocked_attributed_ns={attributed}"));
            }
            if let Some(unattributed) = stats.blocked_unattributed_ns {
                series
                    .coverage
                    .notes
                    .push(format!("blocked_unattributed_ns={unattributed}"));
            }
            if let (Some(attr_iv), Some(unattr_iv)) = (
                stats.blocked_attributed_intervals,
                stats.blocked_unattributed_intervals,
            ) {
                series.coverage.notes.push(format!(
                    "blocked_intervals attributed={attr_iv} unattributed={unattr_iv} conflicting_state={} conflicting_stack={} duplicate_collisions={}",
                    stats.blocked_conflicting_state_intervals,
                    stats.blocked_conflicting_stack_intervals,
                    stats.blocked_duplicate_collisions,
                ));
            }
            series.coverage.observed_records = stats.observed_records;
            series.coverage.total_value = stats.total_value;
            let interrupted = !is_complete_capture(completion);
            let missing = stats.missing_stacks;
            let has_missing = missing.is_some_and(|count| count > 0);
            let has_blocked_gaps = stats.blocked_unattributed_ns.unwrap_or(0) > 0
                || stats.blocked_unattributed_intervals.unwrap_or(0) > 0
                || stats.blocked_conflicting_state_intervals > 0
                || stats.blocked_conflicting_stack_intervals > 0
                || stats.blocked_duplicate_collisions > 0;
            if let Some(count) = missing
                && count > 0
            {
                series
                    .coverage
                    .notes
                    .push(format!("{count} samples had no stack"));
            }
            if interrupted {
                series
                    .coverage
                    .notes
                    .push("xctrace recorder was interrupted or exited nonzero".to_owned());
            }
            series.coverage.status = if has_missing || interrupted || has_blocked_gaps {
                CoverageStatus::Partial
            } else if stats.observed_records.is_some()
                && (missing == Some(0)
                    || matches!(
                        manifest.profile_kind,
                        ProfileKind::Latency | ProfileKind::Offcpu | ProfileKind::Async
                    ))
            {
                CoverageStatus::Complete
            } else {
                CoverageStatus::Unknown
            };
        }
        record
    }

    /// Builds a capture record from a live `offcpu` run (`bpftrace` or `perf-sched`).
    #[must_use]
    pub(crate) fn from_offcpu(
        manifest: &RunManifest,
        method_label: &str,
        summary_json: &serde_json::Value,
        completion: ProfileCompletion,
    ) -> Self {
        let mut record = live_record_from_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            series.raw_refs = live_raw_refs(manifest);
            series.process.exit_status = completion.workload.exit_status();
            series.coverage.notes.clear();
            series.method = CollectionMethod::Exact {
                mechanism: format!("offcpu:{method_label}"),
            };
            if let Some(pid) = summary_json
                .get("target_pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
            {
                series.process.pid = Some(pid);
            }
            if let Some(scope) = summary_json
                .get("scope")
                .and_then(serde_json::Value::as_str)
            {
                series.source.scope = Some(scope.to_owned());
            }
            if manifest.profile_kind == ProfileKind::Async {
                series.source.scope = Some(crate::backends::ASYNC_OS_THREADS_SCOPE.to_owned());
            }
            let normal_exit = is_complete_capture(completion);
            if summary_json
                .get("weight_unit")
                .and_then(serde_json::Value::as_str)
                == Some("nanoseconds")
            {
                series.unit = MeasurementUnit::Nanoseconds;
                if let Some(total) = summary_json
                    .get("total_offcpu_ns")
                    .and_then(serde_json::Value::as_u64)
                {
                    series.coverage.total_value = Some(total);
                    series.coverage.status = if normal_exit {
                        CoverageStatus::Complete
                    } else {
                        CoverageStatus::Partial
                    };
                }
            } else if let Some(wait_ms) = summary_json
                .get("total_wait_ms")
                .and_then(serde_json::Value::as_f64)
            {
                series.unit = MeasurementUnit::Nanoseconds;
                if let Some(wait_ns) = ms_f64_to_ns_u64(wait_ms) {
                    series.coverage.total_value = Some(wait_ns);
                    series.coverage.notes.push(format!(
                        "total_wait_ms={wait_ms} converted to integer nanoseconds"
                    ));
                    series.coverage.status = if normal_exit {
                        CoverageStatus::Complete
                    } else {
                        CoverageStatus::Partial
                    };
                } else {
                    series.coverage.notes.push(format!(
                        "total_wait_ms={wait_ms} could not be represented as non-negative u64 nanoseconds"
                    ));
                }
                if let Some(delay_ms) = summary_json
                    .get("total_sched_delay_ms")
                    .and_then(serde_json::Value::as_f64)
                {
                    series.coverage.notes.push(format!(
                        "total_sched_delay_ms={delay_ms} (kept separate from total_wait_ms)"
                    ));
                }
                if let Some(run_ms) = summary_json
                    .get("total_run_ms")
                    .and_then(serde_json::Value::as_f64)
                {
                    series.coverage.notes.push(format!("total_run_ms={run_ms}"));
                }
                if let Some(threads) = summary_json
                    .get("threads")
                    .and_then(serde_json::Value::as_array)
                {
                    let intervals = threads.iter().try_fold(0_u64, |acc, row| {
                        let count = row
                            .get("intervals")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        acc.checked_add(count)
                    });
                    series.coverage.observed_records = intervals;
                    if intervals == Some(0) {
                        series.coverage.total_value = None;
                        series.coverage.status = CoverageStatus::Unknown;
                        series
                            .coverage
                            .notes
                            .push("no target scheduling intervals recognized".to_owned());
                    }
                }
            }
        }
        record
    }

    /// Builds a capture record from a live `strace` run.
    #[must_use]
    pub(crate) fn from_strace(
        manifest: &RunManifest,
        total_calls: u64,
        total_seconds: f64,
        completion: ProfileCompletion,
    ) -> Self {
        let mut record = live_record_from_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            series.raw_refs = live_raw_refs(manifest);
            series.quantity = MeasurementQuantity::SyscallCount;
            series.unit = MeasurementUnit::Count;
            series.process.exit_status = completion.workload.exit_status();
            series.coverage.observed_records = Some(total_calls);
            series.coverage.total_value = Some(total_calls);
            series.coverage.notes = vec![format!("total_seconds={total_seconds:.9}")];
            series.coverage.status = if is_complete_capture(completion) {
                CoverageStatus::Complete
            } else {
                CoverageStatus::Partial
            };
        }
        record
    }

    /// Builds a capture record from a live `heaptrack` run without conflating
    /// peak live bytes with cumulative allocation totals.
    #[must_use]
    pub(crate) fn from_heaptrack(
        manifest: &RunManifest,
        summary: &crate::summary::heap::HeapProfileSummary,
        completion: ProfileCompletion,
    ) -> Self {
        Self::from_heaptrack_with_pid(manifest, summary, completion, None)
    }

    /// Builds a capture record from a live `heaptrack` run, optionally recording
    /// the attached target PID.
    #[must_use]
    pub(crate) fn from_heaptrack_with_pid(
        manifest: &RunManifest,
        summary: &crate::summary::heap::HeapProfileSummary,
        completion: ProfileCompletion,
        target_pid: Option<u32>,
    ) -> Self {
        build_heap_capture(manifest, "heaptrack", summary, completion, target_pid)
    }

    /// Builds a capture record from a live `macos_heap` run.
    #[must_use]
    pub(crate) fn from_macos_heap(
        manifest: &RunManifest,
        summary: &crate::summary::heap::HeapProfileSummary,
        completion: ProfileCompletion,
    ) -> Self {
        build_heap_capture(manifest, "malloc_history", summary, completion, None)
    }

    /// Builds a capture record from a live `tokio-console` run with separate
    /// non-summable `tasks_busy` and `tasks_scheduled` series, matching the
    /// folded lane's exclusion of unreliable scheduled times.
    #[cfg(any(test, feature = "tokio-console"))]
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub(crate) fn from_tokio_console(
        manifest: &RunManifest,
        summary: &AsyncTaskSummary,
        completion: ProfileCompletion,
    ) -> Self {
        let mut record = live_record_from_manifest(manifest);
        let raw_refs = live_raw_refs(manifest);
        let window = TimeWindow {
            start_ns: None,
            end_ns: None,
            started_at_unix_ms: Some(manifest.started_at_unix_ms),
            ended_at_unix_ms: manifest.ended_at_unix_ms,
        };
        let stream_incomplete = !is_complete_capture(completion);
        let zero_updates = summary.updates_received == 0;
        let no_task_metrics = zero_updates || summary.tasks.is_empty();
        let busy_fold = if no_task_metrics {
            Ok((None, None))
        } else {
            let total = summary
                .tasks
                .iter()
                .try_fold(0_u64, |acc, task| acc.checked_add(task.busy_ns));
            match total {
                Some(sum) => Ok((
                    Some(sum),
                    Some(u64::try_from(summary.tasks.len()).unwrap_or(u64::MAX)),
                )),
                None => Err("tasks_busy sum overflowed u64"),
            }
        };
        let mut excluded_unreliable = 0_usize;
        let sched_fold = if no_task_metrics {
            Ok((None, None))
        } else {
            let mut sum = 0_u64;
            let mut count = 0_usize;
            let mut overflowed = false;
            for task in &summary.tasks {
                if task.has_unreliable_scheduled_time() {
                    excluded_unreliable += 1;
                    continue;
                }
                count += 1;
                if let Some(next) = sum.checked_add(task.scheduled_ns) {
                    sum = next;
                } else {
                    overflowed = true;
                    break;
                }
            }
            if overflowed {
                Err("tasks_scheduled sum overflowed u64")
            } else if count == 0 && excluded_unreliable > 0 {
                Ok((None, Some(0)))
            } else {
                Ok((Some(sum), Some(u64::try_from(count).unwrap_or(u64::MAX))))
            }
        };
        let make_series = |id: &str,
                           quantity: MeasurementQuantity,
                           fold: Result<(Option<u64>, Option<u64>), &'static str>,
                           extra_notes: Vec<String>| {
            let mut notes = vec![format!("updates_received={}", summary.updates_received)];
            notes.extend(extra_notes);
            let (total_value, observed_records, overflowed) = match fold {
                Ok((total, observed)) => (total, observed, false),
                Err(msg) => {
                    notes.push(msg.to_owned());
                    (None, None, true)
                }
            };
            let all_excluded = id == "tasks_scheduled"
                && excluded_unreliable == summary.tasks.len()
                && excluded_unreliable > 0;
            let status = if no_task_metrics || all_excluded {
                CoverageStatus::Unknown
            } else if overflowed
                || stream_incomplete
                || summary.dropped_events > 0
                || (id == "tasks_scheduled" && excluded_unreliable > 0)
            {
                CoverageStatus::Partial
            } else {
                CoverageStatus::Complete
            };
            let uncertainty = if zero_updates {
                Uncertainty::Unknown {
                    reason: Some("no console-subscriber updates received".to_owned()),
                }
            } else if summary.tasks.is_empty() {
                Uncertainty::Unknown {
                    reason: Some(
                        "console-subscriber updates contained no task statistics".to_owned(),
                    ),
                }
            } else if all_excluded {
                Uncertainty::Unknown {
                    reason: Some(format!(
                        "all {excluded_unreliable} observed tasks had unreliable scheduled_ns"
                    )),
                }
            } else if overflowed {
                Uncertainty::Unknown {
                    reason: Some("task duration total overflowed u64".to_owned()),
                }
            } else if summary.dropped_events > 0 {
                Uncertainty::Unknown {
                    reason: Some(format!(
                        "{} console-subscriber events were dropped during capture",
                        summary.dropped_events
                    )),
                }
            } else if stream_incomplete {
                Uncertainty::Unknown {
                    reason: Some("tokio-console stream did not complete cleanly".to_owned()),
                }
            } else if id == "tasks_scheduled" && excluded_unreliable > 0 {
                Uncertainty::Unknown {
                    reason: Some(format!(
                        "excluded {excluded_unreliable} tasks with unreliable scheduled_ns"
                    )),
                }
            } else {
                Uncertainty::Exact
            };
            let lane_file = if id == "tasks_busy" {
                crate::artifacts::STACKS_TASKS_BUSY_FOLDED
            } else {
                crate::artifacts::STACKS_TASKS_SCHEDULED_FOLDED
            };
            let lane_raw_refs = raw_refs
                .iter()
                .filter(|r| {
                    let name = r
                        .artifact
                        .file_name()
                        .and_then(|v| v.to_str())
                        .unwrap_or("");
                    name.starts_with("profile.raw.") || name == lane_file
                })
                .cloned()
                .collect();
            MeasurementSeries {
                id: id.to_owned(),
                quantity,
                unit: MeasurementUnit::Nanoseconds,
                method: CollectionMethod::Exact {
                    mechanism: "grpc_watch_updates".to_owned(),
                },
                source: CollectorSource {
                    collector: "console_subscriber".to_owned(),
                    backend: Some(BackendName::TokioConsole),
                    runtime: Some(summary.runtime.as_str().to_owned()),
                    scope: Some(id.to_owned()),
                    event: None,
                    tool_version: None,
                },
                window: window.clone(),
                clock: ClockDomain::Unknown,
                process: ProcessLifetime {
                    executable: manifest.command.first().cloned(),
                    exit_status: completion.workload.exit_status(),
                    ..ProcessLifetime::default()
                },
                execution_unit: ExecutionUnit::Unknown,
                stack: StackInfo {
                    mode: StackCaptureMode::RuntimeFrames,
                    symbolized: SymbolizationState::Unknown,
                    notes: vec![
                        "task busy time and scheduled queue wait are separate lanes; do not sum across lanes"
                            .to_owned(),
                    ],
                },
                uncertainty,
                coverage: CoverageInfo {
                    status,
                    observed_records,
                    dropped_records: (!zero_updates).then_some(summary.dropped_events),
                    unresolved_frames: None,
                    total_value,
                    notes,
                },
                raw_refs: lane_raw_refs,
                observations: Vec::new(),
                beam: None,
            }
        };
        let sched_notes = if excluded_unreliable > 0 {
            vec![format!(
                "excluded_unreliable_scheduled_tasks={excluded_unreliable} (block_on/unreliable scheduled_ns excluded to match folded lane)"
            )]
        } else {
            Vec::new()
        };
        record.series = vec![
            make_series(
                "tasks_busy",
                MeasurementQuantity::TaskBusyTime,
                busy_fold,
                Vec::new(),
            ),
            make_series(
                "tasks_scheduled",
                MeasurementQuantity::TaskScheduledWait,
                sched_fold,
                sched_notes,
            ),
        ];
        record
    }

    /// Merges real OS-thread and Tokio-task capture records from a dual async run
    /// while preserving each collector's original clock, window, process lifetime,
    /// and coverage metadata without duplicating synthetic OS companion series.
    #[must_use]
    pub(crate) fn merge_dual_async(
        manifest: &RunManifest,
        os_capture: Option<Self>,
        task_capture: Self,
    ) -> Self {
        let mut merged = live_record_from_manifest(manifest);
        // Strip any synthetic OS companion series from a fallback task capture.
        let mut series = task_capture
            .series
            .into_iter()
            .filter(|entry| !is_synthetic_os_companion(entry))
            .collect::<Vec<_>>();
        let mut used_ids = series
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<BTreeSet<_>>();
        let push_unique = |series: &mut Vec<MeasurementSeries>,
                           used_ids: &mut BTreeSet<String>,
                           mut entry: MeasurementSeries| {
            if used_ids.contains(&entry.id) {
                let mut candidate = format!("os_threads_{}", entry.id);
                let mut index = 2_usize;
                while used_ids.contains(&candidate) {
                    candidate = format!("os_threads_{}_{index}", entry.id);
                    index += 1;
                }
                entry.id = candidate;
            }
            used_ids.insert(entry.id.clone());
            series.push(entry);
        };
        if let Some(os) = os_capture {
            for entry in os.series {
                push_unique(&mut series, &mut used_ids, entry);
            }
        } else if let Some(companion) = merged
            .series
            .iter()
            .find(|entry| is_synthetic_os_companion(entry))
            .cloned()
        {
            push_unique(&mut series, &mut used_ids, companion);
        }
        merged.series = series;
        merged
    }
}

fn is_synthetic_os_companion(entry: &MeasurementSeries) -> bool {
    entry.source.collector == "os_threads"
        && entry.source.backend.is_none()
        && entry.source.scope.as_deref() == Some("os_threads")
}

fn is_complete_capture(completion: ProfileCompletion) -> bool {
    completion.recorder_status == Some(0)
        && completion.cancellation_signal.is_none()
        && !matches!(
            completion.workload,
            WorkloadOutcome::Interrupted
                | WorkloadOutcome::DurationLimited
                | WorkloadOutcome::Incomplete
        )
}

fn live_record_from_manifest(manifest: &RunManifest) -> CaptureRecord {
    let mut series = legacy_manifest_series(manifest);
    for entry in &mut series {
        entry.stack.notes.clear();
        entry.coverage.notes.clear();
        if matches!(
            &entry.uncertainty,
            Uncertainty::Unknown { reason: Some(r) } if r.contains("legacy")
        ) {
            entry.uncertainty = Uncertainty::Unknown { reason: None };
        }
    }
    CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: derive_capture_id(manifest),
        name: manifest.name.clone(),
        command: manifest.command.clone(),
        cwd: Some(manifest.cwd.clone()),
        platform: manifest.platform.clone(),
        started_at_unix_ms: manifest.started_at_unix_ms,
        ended_at_unix_ms: manifest.ended_at_unix_ms,
        exit_status: manifest.exit_status,
        record_target: manifest.record_target.clone(),
        series,
        diagnostics: manifest.diagnostics.clone(),
        legacy_manifest: Some(manifest.clone()),
    }
}

fn live_raw_refs(manifest: &RunManifest) -> Vec<RawRecordRef> {
    manifest
        .artifacts
        .iter()
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("");
            name.starts_with("profile.raw.") || name.ends_with(".folded")
        })
        .map(|artifact| RawRecordRef {
            artifact: artifact.clone(),
            record_id: None,
            offset: None,
            line: None,
            format: None,
        })
        .collect()
}

fn build_heap_capture(
    manifest: &RunManifest,
    mechanism: &str,
    summary: &crate::summary::heap::HeapProfileSummary,
    completion: ProfileCompletion,
    target_pid: Option<u32>,
) -> CaptureRecord {
    let mut record = live_record_from_manifest(manifest);
    if let Some(series) = record.series.first_mut() {
        series.raw_refs = live_raw_refs(manifest);
        series.quantity = MeasurementQuantity::AllocationCount;
        series.unit = MeasurementUnit::Count;
        series.method = CollectionMethod::Exact {
            mechanism: mechanism.to_owned(),
        };
        series.process.pid = target_pid;
        series.process.exit_status = completion.workload.exit_status();
        series.coverage.observed_records = summary.total_allocations;
        series.coverage.total_value = summary.total_allocations;
        series.coverage.notes.clear();
        if let Some(peak) = summary.peak_heap_bytes {
            series
                .coverage
                .notes
                .push(format!("peak_heap_bytes={peak}"));
        }
        if let Some(leaked) = summary.leaked_bytes {
            series.coverage.notes.push(format!("leaked_bytes={leaked}"));
        }
        if let Some(temp) = summary.temporary_allocations {
            series
                .coverage
                .notes
                .push(format!("temporary_allocations={temp}"));
        }
        if summary.total_allocations.is_some() {
            series.coverage.status = if target_pid.is_none() && is_complete_capture(completion) {
                CoverageStatus::Complete
            } else {
                CoverageStatus::Partial
            };
        }
    }
    record
}

fn ms_f64_to_ns_u64(ms: f64) -> Option<u64> {
    const TWO_POW_32: f64 = 4_294_967_296.0;
    const TWO_POW_64: f64 = TWO_POW_32 * TWO_POW_32;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    let ns = (ms * 1_000_000.0).round();
    if !ns.is_finite() || ns < 0.0 || ns >= TWO_POW_64 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(ns as u64)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod backend_emission_tests {
    use super::*;
    use crate::backends::async_runtime::{AsyncRuntimeKind, AsyncTaskEntry, AsyncTaskSummary};
    use crate::cli::ProfileKind;
    use crate::manifest::{BackendName, NativeMeasurement, RequestedControls, RunManifest};
    use crate::summary::timeline::TimelineSummary;
    use crate::symbols::SymbolizerKind;

    fn base_manifest(backend: BackendName, kind: ProfileKind) -> RunManifest {
        RunManifest {
            name: Some("test".to_owned()),
            command: vec!["true".to_owned()],
            cwd: PathBuf::from("/tmp"),
            profile_kind: kind,
            requested_backend: backend,
            actual_backend: backend,
            fallback_reason: None,
            platform: "linux".to_owned(),
            started_at_unix_ms: 100,
            ended_at_unix_ms: Some(200),
            exit_status: Some(0),
            requested_controls: RequestedControls {
                frequency: 997,
                event: PerfEvent::Cycles,
                call_graph: PerfCallGraph::Dwarf,
                symbols: true,
                symbolizer: SymbolizerKind::RustAddr2line,
                duration_secs: 60,
            },
            measurement: None,
            record_target: "command".to_owned(),
            duration_secs: None,
            tool_versions: Vec::new(),
            artifacts: vec![PathBuf::from("run.json"), PathBuf::from("stacks.folded")],
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn linux_perf_preserves_overlapping_loss_counters_without_summing() {
        let mut manifest = base_manifest(BackendName::LinuxPerf, ProfileKind::Cpu);
        manifest.measurement = Some(NativeMeasurement::Perf {
            frequency: 997,
            event: PerfEvent::Cycles,
            call_graph: PerfCallGraph::Dwarf,
        });
        let profile = PerfProfileSummary {
            beam_pids: Vec::new(),
            total_samples: 10,
            weighted_samples: 1000,
            lost_records: 1,
            lost_samples: 2,
            dropped_samples: 3,
            unassigned_samples: 0,
            threads: Vec::new(),
            timeline: TimelineSummary {
                bucket_width_ns: 1_000_000_000,
                first_sample_ns: Some(50),
                last_sample_ns: Some(950),
                duration_ns: Some(900),
                untimed_samples: 0,
                buckets: Vec::new(),
            },
        };
        let ok = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Completed(0),
            cancellation_signal: None,
        };
        let record = CaptureRecord::from_linux_perf(&manifest, &profile, Some(42), ok, false);
        record.validate().unwrap();
        let series = &record.series[0];
        // Sample extrema are recorded in notes, not as half-open exclusive windows,
        // and no synthetic capture-local lifetime ID is invented.
        assert_eq!(series.window.start_ns, None);
        assert_eq!(series.window.end_ns, None);
        assert_eq!(series.clock, ClockDomain::Unknown);
        assert_eq!(series.process.pid, Some(42));
        assert_eq!(series.process.lifetime_id, None);
        assert_eq!(series.process.exit_status, Some(0));
        assert_eq!(series.coverage.status, CoverageStatus::Partial);
        assert_eq!(series.coverage.observed_records, Some(10));
        assert_eq!(series.coverage.total_value, Some(1000));
        assert_eq!(series.coverage.dropped_records, None);
        assert!(matches!(
            series.uncertainty,
            Uncertainty::CounterOverlap { .. }
        ));
        let joined_notes = series.coverage.notes.join("\n");
        assert!(joined_notes.contains("observed_sample_min_ns=50"));
        assert!(joined_notes.contains("PERF_RECORD_LOST=1"));
        assert!(joined_notes.contains("non-BPF LOST_SAMPLES=2"));
        assert!(joined_notes.contains("BPF LOST_SAMPLES=3"));

        let clean = PerfProfileSummary {
            lost_records: 0,
            lost_samples: 0,
            dropped_samples: 0,
            ..profile
        };
        let clean_record = CaptureRecord::from_linux_perf(&manifest, &clean, None, ok, false);
        assert_eq!(
            clean_record.series[0].coverage.status,
            CoverageStatus::Complete
        );
        assert_eq!(clean_record.series[0].coverage.dropped_records, Some(0));
        assert_eq!(clean_record.series[0].process.lifetime_id, None);

        let interrupted = ProfileCompletion {
            recorder_status: None,
            workload: WorkloadOutcome::Interrupted,
            cancellation_signal: Some(2),
        };
        let int_record =
            CaptureRecord::from_linux_perf(&manifest, &clean, Some(42), interrupted, false);
        assert_eq!(
            int_record.series[0].coverage.status,
            CoverageStatus::Partial
        );
        assert_eq!(int_record.series[0].process.exit_status, None);
        assert!(
            int_record.series[0]
                .raw_refs
                .iter()
                .all(|r| r.artifact != *"run.json")
        );
    }

    #[test]
    fn xctrace_records_pid_exit_outcome_and_fractional_samples_fallback() {
        let mut manifest = base_manifest(BackendName::MacosXctrace, ProfileKind::Cpu);
        manifest.platform = "macos".to_owned();
        manifest.measurement = Some(NativeMeasurement::Xctrace {
            template: "Time Profiler".to_owned(),
            weight_unit: XctraceWeightUnit::Nanoseconds,
        });
        let stats = XctraceCaptureStats {
            pid: 777,
            observed_records: Some(25),
            total_value: Some(25),
            missing_stacks: Some(2),
            first_sample_ns: Some(10),
            last_sample_ns: Some(90),
            samples_fallback: true,
            ..XctraceCaptureStats::default()
        };
        let attach = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Unobserved,
            cancellation_signal: None,
        };
        let record = CaptureRecord::from_xctrace(&manifest, &stats, attach);
        record.validate().unwrap();
        let series = &record.series[0];
        assert_eq!(series.quantity, MeasurementQuantity::SampleCount);
        assert_eq!(series.unit, MeasurementUnit::Samples);
        assert_eq!(series.process.pid, Some(777));
        assert_eq!(series.process.lifetime_id, None);
        assert_eq!(series.process.exit_status, None);
        assert_eq!(series.clock, ClockDomain::Unknown);
        assert_eq!(series.window.start_ns, None);
        assert_eq!(series.coverage.status, CoverageStatus::Partial);
        assert!(
            series
                .coverage
                .notes
                .iter()
                .any(|n| n.contains("2 samples had no stack"))
        );

        let unknown_missing = XctraceCaptureStats {
            missing_stacks: None,
            ..stats
        };
        let unknown_record = CaptureRecord::from_xctrace(&manifest, &unknown_missing, attach);
        assert_eq!(
            unknown_record.series[0].coverage.status,
            CoverageStatus::Unknown
        );
    }

    #[test]
    fn tokio_console_and_dual_merge_exclude_unreliable_scheduled_and_dedup_companions() {
        let task_manifest = base_manifest(BackendName::TokioConsole, ProfileKind::Async);
        let summary = AsyncTaskSummary {
            runtime: AsyncRuntimeKind::Tokio,
            source: "tokio-console".to_owned(),
            scope: "tasks".to_owned(),
            unit: "nanoseconds".to_owned(),
            scope_note: "test".to_owned(),
            endpoint: None,
            capture_window_ms: Some(100),
            updates_received: 5,
            dropped_events: 0,
            total_tasks_observed: 3,
            active_tasks: 1,
            completed_tasks: 2,
            tasks: vec![
                AsyncTaskEntry {
                    busy_ns: 120,
                    scheduled_ns: 10_000_000_000,
                    unreliable_scheduled_reason: Some("block_on root".to_owned()),
                    ..AsyncTaskEntry::default()
                },
                AsyncTaskEntry {
                    busy_ns: 80,
                    scheduled_ns: 2_000_000,
                    ..AsyncTaskEntry::default()
                },
                AsyncTaskEntry {
                    busy_ns: 50,
                    scheduled_ns: 500_000,
                    ..AsyncTaskEntry::default()
                },
            ],
            resources: Vec::new(),
            warnings: Vec::new(),
            diagnostics: Vec::new(),
            extra: BTreeMap::new(),
        };
        let ok = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Completed(0),
            cancellation_signal: None,
        };
        let task_capture = CaptureRecord::from_tokio_console(&task_manifest, &summary, ok);
        task_capture.validate().unwrap();
        assert_eq!(task_capture.series.len(), 2);
        assert_eq!(task_capture.series[0].id, "tasks_busy");
        assert_eq!(task_capture.series[0].coverage.total_value, Some(250));
        assert_eq!(task_capture.series[0].coverage.observed_records, Some(3));
        assert_eq!(
            task_capture.series[0].coverage.status,
            CoverageStatus::Complete
        );
        assert_eq!(task_capture.series[1].id, "tasks_scheduled");
        // Excludes the 10s unreliable block_on root task to match folded_scheduled_stacks().
        assert_eq!(task_capture.series[1].coverage.total_value, Some(2_500_000));
        assert_eq!(task_capture.series[1].coverage.observed_records, Some(2));
        assert_eq!(
            task_capture.series[1].coverage.status,
            CoverageStatus::Partial
        );

        assert_tokio_console_incomplete_and_zero(&task_manifest, summary, ok);

        let mut os_manifest = base_manifest(BackendName::MacosXctrace, ProfileKind::Async);
        os_manifest.platform = "macos".to_owned();
        os_manifest.measurement = Some(NativeMeasurement::Xctrace {
            template: "System Trace".to_owned(),
            weight_unit: XctraceWeightUnit::Nanoseconds,
        });
        assert_dual_merge_preserves_os_and_dedups_companion(
            task_manifest,
            &os_manifest,
            task_capture,
            ok,
        );
    }

    fn assert_tokio_console_incomplete_and_zero(
        task_manifest: &RunManifest,
        summary: AsyncTaskSummary,
        ok: ProfileCompletion,
    ) {
        let failed_stream = ProfileCompletion {
            recorder_status: Some(1),
            workload: WorkloadOutcome::Incomplete,
            cancellation_signal: None,
        };
        let failed_capture =
            CaptureRecord::from_tokio_console(task_manifest, &summary, failed_stream);
        assert_eq!(
            failed_capture.series[0].coverage.status,
            CoverageStatus::Partial
        );
        assert!(matches!(
            failed_capture.series[0].uncertainty,
            Uncertainty::Unknown { .. }
        ));
        let zero = AsyncTaskSummary {
            updates_received: 0,
            tasks: Vec::new(),
            ..summary
        };
        let zero_capture = CaptureRecord::from_tokio_console(task_manifest, &zero, ok);
        assert_eq!(zero_capture.series[0].coverage.total_value, None);
        assert_eq!(
            zero_capture.series[0].coverage.status,
            CoverageStatus::Unknown
        );
        assert!(matches!(
            zero_capture.series[0].uncertainty,
            Uncertainty::Unknown { .. }
        ));
    }

    fn assert_dual_merge_preserves_os_and_dedups_companion(
        mut dual_manifest: RunManifest,
        os_manifest: &RunManifest,
        task_capture: CaptureRecord,
        ok: ProfileCompletion,
    ) {
        let os_capture = CaptureRecord::from_xctrace(
            os_manifest,
            &XctraceCaptureStats {
                pid: 99,
                observed_records: Some(4),
                total_value: Some(400),
                missing_stacks: Some(0),
                first_sample_ns: Some(1),
                last_sample_ns: Some(9),
                ..XctraceCaptureStats::default()
            },
            ok,
        );
        dual_manifest.record_target = "command_dual".to_owned();
        dual_manifest.measurement = Some(NativeMeasurement::AsyncRuntime {
            runtime: "tokio".to_owned(),
            collector: "console_subscriber".to_owned(),
            scope: "tasks".to_owned(),
            unit: "nanoseconds".to_owned(),
            method: "grpc_watch_updates".to_owned(),
            dual_completion: Some(crate::manifest::DualCompletion {
                tasks: ok,
                os_threads: ok,
                exit_code: 0,
            }),
        });
        let merged =
            CaptureRecord::merge_dual_async(&dual_manifest, Some(os_capture), task_capture);
        merged.validate().unwrap();
        assert_eq!(merged.series.len(), 3);
        let os_series = merged
            .series
            .iter()
            .find(|s| s.process.pid == Some(99))
            .unwrap();
        assert_eq!(os_series.coverage.total_value, Some(400));
        assert_eq!(os_series.source.scope.as_deref(), Some("os_threads"));
        assert!(
            merged
                .try_sum_series(&["tasks_busy", "tasks_scheduled"])
                .is_err()
        );

        let fallback_task = CaptureRecord::from_legacy_manifest(&dual_manifest);
        let merged_fallback = CaptureRecord::merge_dual_async(&dual_manifest, None, fallback_task);
        merged_fallback.validate().unwrap();
        assert_eq!(
            merged_fallback
                .series
                .iter()
                .filter(|s| s.source.scope.as_deref() == Some("os_threads"))
                .count(),
            1
        );
    }

    #[test]
    fn offcpu_strace_and_heaptrack_builders_preserve_real_totals() {
        let ok = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Completed(0),
            cancellation_signal: None,
        };
        let offcpu_manifest = base_manifest(BackendName::Offcpu, ProfileKind::Offcpu);
        let offcpu_bpf = CaptureRecord::from_offcpu(
            &offcpu_manifest,
            "bpftrace",
            &serde_json::json!({ "weight_unit": "nanoseconds", "total_offcpu_ns": 555 }),
            ok,
        );
        offcpu_bpf.validate().unwrap();
        assert_eq!(offcpu_bpf.series[0].unit, MeasurementUnit::Nanoseconds);
        assert_eq!(offcpu_bpf.series[0].coverage.total_value, Some(555));

        let offcpu_sched = CaptureRecord::from_offcpu(
            &offcpu_manifest,
            "perf-sched",
            &serde_json::json!({
                "target_pid": 314,
                "scope": "workload_process_and_threads",
                "total_wait_ms": 12.5,
                "total_sched_delay_ms": 1.25,
                "total_run_ms": 40.0,
                "threads": [{ "intervals": 3 }, { "intervals": 4 }]
            }),
            ok,
        );
        offcpu_sched.validate().unwrap();
        assert_eq!(offcpu_sched.series[0].process.pid, Some(314));
        assert_eq!(offcpu_sched.series[0].unit, MeasurementUnit::Nanoseconds);
        assert_eq!(
            offcpu_sched.series[0].coverage.total_value,
            Some(12_500_000)
        );
        assert_eq!(offcpu_sched.series[0].coverage.observed_records, Some(7));
        assert!(
            offcpu_sched.series[0]
                .coverage
                .notes
                .iter()
                .any(|n| n.contains("total_sched_delay_ms=1.25"))
        );

        let strace_manifest = base_manifest(BackendName::Strace, ProfileKind::Latency);
        let strace = CaptureRecord::from_strace(&strace_manifest, 17, 0.25, ok);
        strace.validate().unwrap();
        assert_eq!(strace.series[0].quantity, MeasurementQuantity::SyscallCount);
        assert_eq!(strace.series[0].unit, MeasurementUnit::Count);
        assert_eq!(strace.series[0].coverage.total_value, Some(17));
        assert!(strace.series[0].coverage.notes[0].contains("total_seconds=0.25"));

        let heap_manifest = base_manifest(BackendName::Heaptrack, ProfileKind::Memory);
        let heap = CaptureRecord::from_heaptrack(
            &heap_manifest,
            &crate::summary::heap::HeapProfileSummary {
                total_allocations: Some(88),
                peak_heap_bytes: Some(4096),
                temporary_allocations: Some(12),
                leaked_bytes: Some(256),
                peak_rss_bytes: None,
                runtime_seconds: None,
            },
            ok,
        );
        heap.validate().unwrap();
        assert_eq!(
            heap.series[0].quantity,
            MeasurementQuantity::AllocationCount
        );
        assert_eq!(heap.series[0].unit, MeasurementUnit::Count);
        assert_eq!(heap.series[0].coverage.total_value, Some(88));
        assert!(
            heap.series[0]
                .coverage
                .notes
                .iter()
                .any(|n| n.contains("peak_heap_bytes=4096"))
        );
        assert_eq!(heap.series[0].stack.notes, [] as [String; 0]);
    }

    #[test]
    fn heaptrack_with_pid_records_target_pid_and_record_target() {
        let mut manifest = base_manifest(BackendName::Heaptrack, ProfileKind::Memory);
        manifest.record_target = "process".to_owned();
        let completion = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Unobserved,
            cancellation_signal: None,
        };
        let record = CaptureRecord::from_heaptrack_with_pid(
            &manifest,
            &crate::summary::heap::HeapProfileSummary {
                total_allocations: Some(12),
                peak_heap_bytes: Some(1024),
                temporary_allocations: None,
                leaked_bytes: None,
                peak_rss_bytes: None,
                runtime_seconds: None,
            },
            completion,
            Some(4242),
        );
        record.validate().unwrap();
        assert_eq!(record.record_target, "process");
        assert_eq!(record.series[0].process.pid, Some(4242));
        assert_eq!(record.series[0].coverage.status, CoverageStatus::Partial);
    }

    #[test]
    fn round_two_empty_populations_incomplete_runs_and_xctrace_latency() {
        let ok = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Completed(0),
            cancellation_signal: None,
        };
        let incomplete = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Incomplete,
            cancellation_signal: None,
        };

        // Failed/interrupted linux_perf leaves dropped_records unknown (None).
        let perf_manifest = base_manifest(BackendName::LinuxPerf, ProfileKind::Cpu);
        let empty_perf = PerfProfileSummary {
            beam_pids: Vec::new(),
            total_samples: 0,
            weighted_samples: 0,
            lost_records: 0,
            lost_samples: 0,
            dropped_samples: 0,
            unassigned_samples: 0,
            threads: Vec::new(),
            timeline: crate::summary::timeline::TimelineSummary {
                bucket_width_ns: 1,
                first_sample_ns: None,
                last_sample_ns: None,
                duration_ns: None,
                untimed_samples: 0,
                buckets: Vec::new(),
            },
        };
        let perf = CaptureRecord::from_linux_perf(
            &perf_manifest,
            &empty_perf,
            Some(42),
            incomplete,
            false,
        );
        assert_eq!(perf.series[0].coverage.status, CoverageStatus::Partial);
        assert_eq!(perf.series[0].coverage.dropped_records, None);
        assert_eq!(perf.series[0].stack.notes, [] as [String; 0]);

        // Empty perf-sched target intervals stay Unknown with absent total_value.
        let offcpu_manifest = base_manifest(BackendName::Offcpu, ProfileKind::Offcpu);
        let empty_sched = CaptureRecord::from_offcpu(
            &offcpu_manifest,
            "perf-sched",
            &serde_json::json!({
                "target_pid": 7,
                "total_wait_ms": 0.0,
                "threads": []
            }),
            ok,
        );
        assert_eq!(empty_sched.series[0].coverage.total_value, None);
        assert_eq!(
            empty_sched.series[0].coverage.status,
            CoverageStatus::Unknown
        );

        // Clean xctrace Latency is Complete with checked integer duration note.
        let lat_manifest = base_manifest(BackendName::MacosXctrace, ProfileKind::Latency);
        let lat = CaptureRecord::from_xctrace(
            &lat_manifest,
            &XctraceCaptureStats {
                pid: 9,
                observed_records: Some(5),
                total_value: Some(5),
                syscall_total_seconds: Some(0.001),
                syscall_total_ns: Some(1_000_000),
                ..XctraceCaptureStats::default()
            },
            ok,
        );
        assert_eq!(lat.series[0].coverage.status, CoverageStatus::Complete);
        assert!(
            lat.series[0]
                .coverage
                .notes
                .iter()
                .any(|n| n == "total_duration_ns=1000000")
        );
    }

    #[test]
    fn round_two_tokio_empty_and_unreliable_do_not_fabricate_zero() {
        let ok = ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Completed(0),
            cancellation_signal: None,
        };
        let task_manifest = base_manifest(BackendName::TokioConsole, ProfileKind::Async);
        let meta_only = AsyncTaskSummary {
            runtime: AsyncRuntimeKind::Tokio,
            source: "tokio-console".to_owned(),
            scope: "tasks".to_owned(),
            unit: "nanoseconds".to_owned(),
            scope_note: "test".to_owned(),
            endpoint: None,
            capture_window_ms: Some(100),
            updates_received: 2,
            dropped_events: 0,
            total_tasks_observed: 0,
            active_tasks: 0,
            completed_tasks: 0,
            tasks: Vec::new(),
            resources: Vec::new(),
            warnings: Vec::new(),
            diagnostics: Vec::new(),
            extra: BTreeMap::new(),
        };
        let meta_cap = CaptureRecord::from_tokio_console(&task_manifest, &meta_only, ok);
        assert_eq!(meta_cap.series[0].coverage.total_value, None);
        assert_eq!(meta_cap.series[0].coverage.status, CoverageStatus::Unknown);
        let only_unreliable = AsyncTaskSummary {
            total_tasks_observed: 1,
            tasks: vec![AsyncTaskEntry {
                busy_ns: 10,
                scheduled_ns: 999,
                unreliable_scheduled_reason: Some("block_on".to_owned()),
                ..AsyncTaskEntry::default()
            }],
            ..meta_only
        };
        let unrel_cap = CaptureRecord::from_tokio_console(&task_manifest, &only_unreliable, ok);
        assert_eq!(unrel_cap.series[1].coverage.total_value, None);
        assert_eq!(unrel_cap.series[1].coverage.status, CoverageStatus::Unknown);
    }
}
