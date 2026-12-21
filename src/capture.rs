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
    /// Original single-source manifest retained verbatim when converted from legacy `run.json`.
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
            (Some(a_start), Some(a_end), Some(b_start), Some(b_end)) => {
                a_end <= b_start || b_end <= a_start
            }
            _ => false,
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        match (self.start_ns, self.end_ns, other.start_ns, other.end_ns) {
            (Some(a_start), Some(a_end), Some(b_start), Some(b_end)) => {
                a_start < b_end && b_start < a_end
            }
            _ => false,
        }
    }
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
    fn is_comparable_monotonic(&self) -> bool {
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
    ArithmeticOverflow {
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
            Self::ArithmeticOverflow { series_id, detail } => {
                write!(f, "series '{series_id}' overflowed u64: {detail}")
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
            for obs in &series.observations {
                if let Some(window) = &obs.window
                    && !window.is_valid()
                {
                    return Err(CaptureValidationError::InvalidWindow {
                        series_id: series.id.clone(),
                    });
                }
                if let Some(process) = &obs.process
                    && !process.is_valid()
                {
                    return Err(CaptureValidationError::InvalidProcessLifetime {
                        series_id: series.id.clone(),
                    });
                }
                if let Some(uncertainty) = &obs.uncertainty {
                    validate_uncertainty(&series.id, uncertainty)?;
                }
            }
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

        let first = selected[0];
        for (idx, right) in selected.iter().enumerate().skip(1) {
            check_pair_compatible(first, right)?;
            for left in &selected[..idx] {
                if left.quantity == MeasurementQuantity::RetainedBytes {
                    let simultaneous_disjoint_processes =
                        left.process.is_disjoint_from(&right.process)
                            && left.clock.is_comparable_monotonic()
                            && left.clock == right.clock
                            && left.window.overlaps(&right.window);
                    if !simultaneous_disjoint_processes {
                        return Err(SumRejection::NonAdditiveQuantity {
                            first_id: left.id.clone(),
                            second_id: right.id.clone(),
                            quantity: left.quantity,
                        });
                    }
                }
                check_pair_disjoint(left, right)?;
            }
        }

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
            if series.coverage.status == CoverageStatus::Partial {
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
    let denominator = match series.coverage.status {
        CoverageStatus::Unavailable => None,
        CoverageStatus::Complete => {
            if let Some(total) = series.coverage.total_value {
                Some(total)
            } else if !series.observations.is_empty() {
                Some(series.observations.iter().try_fold(0_u64, |acc, obs| {
                    acc.checked_add(obs.value).ok_or_else(|| {
                        CaptureValidationError::ArithmeticOverflow {
                            series_id: series.id.clone(),
                            detail: "observation sum overflowed while computing denominator",
                        }
                    })
                })?)
            } else {
                None
            }
        }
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
        exit_status: manifest.exit_status,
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
        unit: if event == PerfEvent::Cycles {
            MeasurementUnit::Cycles
        } else {
            MeasurementUnit::Unknown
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
            scope: Some(profile_kind_scope(manifest.profile_kind).to_owned()),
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
            scope: Some(profile_kind_scope(manifest.profile_kind).to_owned()),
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
            scope: Some(profile_kind_scope(manifest.profile_kind).to_owned()),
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
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct XctraceCaptureStats {
    pub pid: u32,
    pub observed_records: Option<u64>,
    pub total_value: Option<u64>,
    pub missing_stacks: Option<u64>,
    pub first_sample_ns: Option<u64>,
    pub last_sample_ns: Option<u64>,
    pub samples_fallback: bool,
    pub blocked_unit: Option<&'static str>,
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

    /// Validates and writes this capture record as pretty-printed JSON.
    ///
    /// # Errors
    /// Returns an error if validation fails, serialization fails, or writing fails.
    pub fn write_to_path(&self, path: &Path) -> std::io::Result<()> {
        self.validate()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        std::fs::write(path, format!("{json}\n"))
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
    /// overlapping perf loss counters into a single physical-loss figure.
    #[must_use]
    pub(crate) fn from_linux_perf(
        manifest: &RunManifest,
        profile: &PerfProfileSummary,
        target_pid: Option<u32>,
        recorder_failed: bool,
    ) -> Self {
        let mut record = Self::from_legacy_manifest(manifest);
        let capture_id = record.capture_id.clone();
        if let Some(series) = record.series.first_mut() {
            series.window.start_ns = profile.timeline.first_sample_ns;
            series.window.end_ns = profile.timeline.last_sample_ns;
            if profile.timeline.first_sample_ns.is_some() {
                series.clock = ClockDomain::Monotonic {
                    source: Some("perf_sample_time".to_owned()),
                };
            }
            series.process.pid = target_pid;
            series.process.lifetime_id = target_pid.map(|pid| format!("{capture_id}:pid:{pid}"));
            series.coverage.observed_records =
                Some(u64::try_from(profile.total_samples).unwrap_or(u64::MAX));
            series.coverage.total_value = Some(profile.weighted_samples);
            series.coverage.notes.clear();
            let any_loss =
                profile.lost_records > 0 || profile.lost_samples > 0 || profile.dropped_samples > 0;
            if any_loss {
                series.coverage.status = CoverageStatus::Partial;
                series.coverage.dropped_records = None;
                let note = format!(
                    "perf loss counters may overlap (not unique physical-loss totals): PERF_RECORD_LOST={}, non-BPF LOST_SAMPLES={}, BPF LOST_SAMPLES={}",
                    profile.lost_records, profile.lost_samples, profile.dropped_samples
                );
                series.uncertainty = Uncertainty::CounterOverlap { note: note.clone() };
                series.coverage.notes.push(note);
            } else {
                series.coverage.status = if recorder_failed {
                    CoverageStatus::Partial
                } else {
                    CoverageStatus::Complete
                };
                series.coverage.dropped_records = Some(0);
            }
        }
        record
    }

    /// Builds a capture record from a live `macos_xctrace` export.
    #[must_use]
    pub(crate) fn from_xctrace(manifest: &RunManifest, stats: &XctraceCaptureStats) -> Self {
        let mut record = Self::from_legacy_manifest(manifest);
        let capture_id = record.capture_id.clone();
        if let Some(series) = record.series.first_mut() {
            series.process.pid = Some(stats.pid);
            series.process.lifetime_id = Some(format!("{capture_id}:pid:{}", stats.pid));
            series.window.start_ns = stats.first_sample_ns;
            series.window.end_ns = stats.last_sample_ns;
            if stats.first_sample_ns.is_some() {
                series.clock = ClockDomain::Monotonic {
                    source: Some("xctrace_sample_time".to_owned()),
                };
            }
            if stats.samples_fallback || stats.blocked_unit == Some("samples") {
                series.quantity = MeasurementQuantity::SampleCount;
                series.unit = MeasurementUnit::Samples;
                series
                    .coverage
                    .notes
                    .push("fractional xctrace weights fell back to sample counts".to_owned());
            }
            series.coverage.observed_records = stats.observed_records;
            series.coverage.total_value = stats.total_value;
            let missing = stats.missing_stacks.unwrap_or(0);
            if missing > 0 {
                series.coverage.status = CoverageStatus::Partial;
                series
                    .coverage
                    .notes
                    .push(format!("{missing} samples had no stack"));
            } else if stats.observed_records.is_some() {
                series.coverage.status = CoverageStatus::Complete;
            }
        }
        record
    }

    /// Builds a capture record from a live `offcpu` run.
    #[must_use]
    pub(crate) fn from_offcpu(
        manifest: &RunManifest,
        method_label: &str,
        summary_json: &serde_json::Value,
    ) -> Self {
        let mut record = Self::from_legacy_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            if summary_json
                .get("weight_unit")
                .and_then(serde_json::Value::as_str)
                == Some("nanoseconds")
            {
                series.unit = MeasurementUnit::Nanoseconds;
            }
            series.method = CollectionMethod::Exact {
                mechanism: format!("offcpu:{method_label}"),
            };
            if let Some(total) = summary_json
                .get("total_offcpu_ns")
                .and_then(serde_json::Value::as_u64)
            {
                series.coverage.total_value = Some(total);
                series.coverage.status = if manifest.exit_status == Some(0) {
                    CoverageStatus::Complete
                } else {
                    CoverageStatus::Partial
                };
            }
        }
        record
    }

    /// Builds a capture record from a live `strace` run.
    #[must_use]
    pub(crate) fn from_strace(manifest: &RunManifest, total_calls: u64) -> Self {
        let mut record = Self::from_legacy_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            series.coverage.observed_records = Some(total_calls);
            series.coverage.status = if manifest.exit_status == Some(0) {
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
        total_allocations: Option<u64>,
        peak_heap_bytes: Option<u64>,
    ) -> Self {
        let mut record = Self::from_legacy_manifest(manifest);
        if let Some(series) = record.series.first_mut() {
            series.coverage.observed_records = total_allocations;
            if let Some(peak) = peak_heap_bytes {
                series
                    .coverage
                    .notes
                    .push(format!("peak_heap_bytes={peak}"));
            }
            if total_allocations.is_some() {
                series.coverage.status = if manifest.exit_status == Some(0) {
                    CoverageStatus::Complete
                } else {
                    CoverageStatus::Partial
                };
            }
        }
        record
    }

    /// Builds a capture record from a live `tokio-console` run with separate
    /// non-summable `tasks_busy` and `tasks_scheduled` series.
    #[cfg(any(test, feature = "tokio-console"))]
    #[must_use]
    pub(crate) fn from_tokio_console(manifest: &RunManifest, summary: &AsyncTaskSummary) -> Self {
        let mut record = Self::from_legacy_manifest(manifest);
        let raw_refs = manifest
            .artifacts
            .iter()
            .map(|artifact| RawRecordRef {
                artifact: artifact.clone(),
                record_id: None,
                offset: None,
                line: None,
                format: None,
            })
            .collect::<Vec<_>>();
        let window = TimeWindow {
            start_ns: None,
            end_ns: None,
            started_at_unix_ms: Some(manifest.started_at_unix_ms),
            ended_at_unix_ms: manifest.ended_at_unix_ms,
        };
        let status = if summary.updates_received == 0 {
            CoverageStatus::Unknown
        } else if summary.dropped_events > 0 {
            CoverageStatus::Partial
        } else {
            CoverageStatus::Complete
        };
        let busy_total = summary
            .tasks
            .iter()
            .try_fold(0_u64, |acc, task| acc.checked_add(task.busy_ns));
        let scheduled_total = summary
            .tasks
            .iter()
            .try_fold(0_u64, |acc, task| acc.checked_add(task.scheduled_ns));
        let observed = Some(u64::try_from(summary.completed_tasks).unwrap_or(u64::MAX));
        let make_series = |id: &str, quantity: MeasurementQuantity, total: Option<u64>| {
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
                    exit_status: manifest.exit_status,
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
                uncertainty: if summary.dropped_events > 0 {
                    Uncertainty::Unknown {
                        reason: Some(format!(
                            "{} console-subscriber events were dropped during capture",
                            summary.dropped_events
                        )),
                    }
                } else {
                    Uncertainty::Exact
                },
                coverage: CoverageInfo {
                    status,
                    observed_records: observed,
                    dropped_records: Some(summary.dropped_events),
                    unresolved_frames: None,
                    total_value: total,
                    notes: vec![format!("updates_received={}", summary.updates_received)],
                },
                raw_refs: raw_refs.clone(),
                observations: Vec::new(),
            }
        };
        record.series = vec![
            make_series("tasks_busy", MeasurementQuantity::TaskBusyTime, busy_total),
            make_series(
                "tasks_scheduled",
                MeasurementQuantity::TaskScheduledWait,
                scheduled_total,
            ),
        ];
        record
    }

    /// Merges real OS-thread and Tokio-task capture records from a dual async run
    /// while preserving each collector's original clock, window, process lifetime,
    /// and coverage metadata.
    #[must_use]
    pub(crate) fn merge_dual_async(
        manifest: &RunManifest,
        os_capture: Option<Self>,
        task_capture: Self,
    ) -> Self {
        let mut merged = Self::from_legacy_manifest(manifest);
        let mut series = task_capture.series;
        let mut used_ids = series
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<BTreeSet<_>>();
        if let Some(os) = os_capture {
            for mut entry in os.series {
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
            }
        } else if let Some(companion) = merged
            .series
            .iter()
            .find(|entry| entry.source.scope.as_deref() == Some("os_threads"))
            .cloned()
        {
            series.push(companion);
        }
        merged.series = series;
        merged
    }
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
        let record = CaptureRecord::from_linux_perf(&manifest, &profile, Some(42), false);
        record.validate().unwrap();
        let series = &record.series[0];
        assert_eq!(series.window.start_ns, Some(50));
        assert_eq!(series.window.end_ns, Some(950));
        assert_eq!(
            series.clock,
            ClockDomain::Monotonic {
                source: Some("perf_sample_time".to_owned())
            }
        );
        assert_eq!(series.process.pid, Some(42));
        assert!(
            series
                .process
                .lifetime_id
                .as_deref()
                .unwrap()
                .ends_with(":pid:42")
        );
        assert_eq!(series.coverage.status, CoverageStatus::Partial);
        assert_eq!(series.coverage.observed_records, Some(10));
        assert_eq!(series.coverage.total_value, Some(1000));
        assert_eq!(series.coverage.dropped_records, None);
        assert!(matches!(
            series.uncertainty,
            Uncertainty::CounterOverlap { .. }
        ));
        assert!(series.coverage.notes[0].contains("PERF_RECORD_LOST=1"));
        assert!(series.coverage.notes[0].contains("non-BPF LOST_SAMPLES=2"));
        assert!(series.coverage.notes[0].contains("BPF LOST_SAMPLES=3"));

        let clean = PerfProfileSummary {
            lost_records: 0,
            lost_samples: 0,
            dropped_samples: 0,
            ..profile
        };
        let clean_record = CaptureRecord::from_linux_perf(&manifest, &clean, None, false);
        assert_eq!(
            clean_record.series[0].coverage.status,
            CoverageStatus::Complete
        );
        assert_eq!(clean_record.series[0].coverage.dropped_records, Some(0));
        assert_eq!(clean_record.series[0].process.lifetime_id, None);
    }

    #[test]
    fn xctrace_records_pid_clock_and_fractional_samples_fallback() {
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
            blocked_unit: None,
        };
        let record = CaptureRecord::from_xctrace(&manifest, &stats);
        record.validate().unwrap();
        let series = &record.series[0];
        assert_eq!(series.quantity, MeasurementQuantity::SampleCount);
        assert_eq!(series.unit, MeasurementUnit::Samples);
        assert_eq!(series.process.pid, Some(777));
        assert_eq!(
            series.clock,
            ClockDomain::Monotonic {
                source: Some("xctrace_sample_time".to_owned())
            }
        );
        assert_eq!(series.coverage.status, CoverageStatus::Partial);
        assert!(
            series
                .coverage
                .notes
                .iter()
                .any(|n| n.contains("2 samples had no stack"))
        );
    }

    #[test]
    fn tokio_console_and_dual_merge_keep_lanes_separate_and_preserve_os_metadata() {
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
            dropped_events: 1,
            total_tasks_observed: 2,
            active_tasks: 0,
            completed_tasks: 2,
            tasks: vec![
                AsyncTaskEntry {
                    busy_ns: 120,
                    scheduled_ns: 300,
                    ..AsyncTaskEntry::default()
                },
                AsyncTaskEntry {
                    busy_ns: 80,
                    scheduled_ns: 200,
                    ..AsyncTaskEntry::default()
                },
            ],
            resources: Vec::new(),
            warnings: Vec::new(),
            diagnostics: Vec::new(),
            extra: BTreeMap::new(),
        };
        let task_capture = CaptureRecord::from_tokio_console(&task_manifest, &summary);
        task_capture.validate().unwrap();
        assert_eq!(task_capture.series.len(), 2);
        assert_eq!(task_capture.series[0].id, "tasks_busy");
        assert_eq!(task_capture.series[0].coverage.total_value, Some(200));
        assert_eq!(task_capture.series[1].id, "tasks_scheduled");
        assert_eq!(task_capture.series[1].coverage.total_value, Some(500));
        assert_eq!(
            task_capture.series[0].coverage.status,
            CoverageStatus::Partial
        );

        let mut os_manifest = base_manifest(BackendName::MacosXctrace, ProfileKind::Async);
        os_manifest.platform = "macos".to_owned();
        os_manifest.measurement = Some(NativeMeasurement::Xctrace {
            template: "System Trace".to_owned(),
            weight_unit: XctraceWeightUnit::Nanoseconds,
        });
        let os_capture = CaptureRecord::from_xctrace(
            &os_manifest,
            &XctraceCaptureStats {
                pid: 99,
                observed_records: Some(4),
                total_value: Some(400),
                missing_stacks: Some(0),
                first_sample_ns: Some(1),
                last_sample_ns: Some(9),
                samples_fallback: false,
                blocked_unit: None,
            },
        );
        let mut dual_manifest = task_manifest;
        dual_manifest.record_target = "command_dual".to_owned();
        dual_manifest.measurement = Some(NativeMeasurement::AsyncRuntime {
            runtime: "tokio".to_owned(),
            collector: "console_subscriber".to_owned(),
            scope: "tasks".to_owned(),
            unit: "nanoseconds".to_owned(),
            method: "grpc_watch_updates".to_owned(),
            dual_completion: None,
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
        assert!(
            merged
                .try_sum_series(&["tasks_busy", "tasks_scheduled"])
                .is_err()
        );
    }

    #[test]
    fn offcpu_strace_and_heaptrack_builders_preserve_real_totals() {
        let offcpu_manifest = base_manifest(BackendName::Offcpu, ProfileKind::Offcpu);
        let offcpu = CaptureRecord::from_offcpu(
            &offcpu_manifest,
            "bpftrace",
            &serde_json::json!({ "weight_unit": "nanoseconds", "total_offcpu_ns": 555 }),
        );
        offcpu.validate().unwrap();
        assert_eq!(offcpu.series[0].unit, MeasurementUnit::Nanoseconds);
        assert_eq!(offcpu.series[0].coverage.total_value, Some(555));

        let strace_manifest = base_manifest(BackendName::Strace, ProfileKind::Latency);
        let strace = CaptureRecord::from_strace(&strace_manifest, 17);
        strace.validate().unwrap();
        assert_eq!(strace.series[0].coverage.observed_records, Some(17));

        let heap_manifest = base_manifest(BackendName::Heaptrack, ProfileKind::Memory);
        let heap = CaptureRecord::from_heaptrack(&heap_manifest, Some(88), Some(4096));
        heap.validate().unwrap();
        assert_eq!(heap.series[0].coverage.observed_records, Some(88));
        assert_eq!(heap.series[0].coverage.total_value, None);
        assert!(
            heap.series[0]
                .coverage
                .notes
                .iter()
                .any(|n| n.contains("peak_heap_bytes=4096"))
        );
    }
}
