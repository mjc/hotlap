use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const BEAM_SIDECAR_SCHEMA_VERSION: u32 = 1;
pub const MAX_SIDECAR_LINE_BYTES: usize = 256 * 1024;
pub const MAX_SIDECAR_RECORDS: usize = 200_000;
pub const MAX_SIDECAR_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeamMetricKind {
    Counter,
    Gauge,
}

impl BeamMetricKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeamSchedulerClass {
    Normal,
    DirtyCpu,
    DirtyIo,
    Aux,
    Poll,
    Unknown,
}

impl BeamSchedulerClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::DirtyCpu => "dirty_cpu",
            Self::DirtyIo => "dirty_io",
            Self::Aux => "aux",
            Self::Poll => "poll",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeamStratum {
    AllProcesses,
    Sampled,
    TopN,
    ExplicitPids,
    Unknown,
}

impl BeamStratum {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AllProcesses => "all_processes",
            Self::Sampled => "sampled",
            Self::TopN => "top_n",
            Self::ExplicitPids => "explicit_pids",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamNodeIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    /// Unique identifier for one `beam.smp` exec incarnation; distinguishes PID reuse.
    pub exec_incarnation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_start_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otp_release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erts_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jit_mode: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamCodeEpoch {
    pub module: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5_hex: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamSeriesMeta {
    pub schema_version: u32,
    pub runtime_source: String,
    pub metric_kind: BeamMetricKind,
    pub node: BeamNodeIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_class: Option<BeamSchedulerClass>,
    pub stratum: BeamStratum,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_epoch: Option<BeamCodeEpoch>,
    /// When set, marks refcounted binary/shared allocations that must not be summed across owners.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_owner_group: Option<String>,
    /// True when a native JIT sample was relabeled/rewritten from raw addresses.
    #[serde(default)]
    pub relabeled_jit: bool,
    /// Optional unknown field names preserved when reading forward-compatible sidecars.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_fields: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BeamAggregationRejection {
    UnsupportedSchemaVersion {
        found: u32,
        expected: u32,
    },
    IncompatibleRuntimeSource {
        first: String,
        second: String,
    },
    IncompatibleMetricKind {
        first: BeamMetricKind,
        second: BeamMetricKind,
    },
    NonAdditiveGauge,
    MismatchedExecIncarnation {
        first: String,
        second: String,
    },
    MissingIdentity {
        detail: &'static str,
    },
    IncompatiblePid {
        first: Option<u32>,
        second: Option<u32>,
    },
    PidReuse {
        pid: u32,
        first_start: Option<u64>,
        second_start: Option<u64>,
    },
    IncompatibleNode {
        first: Option<String>,
        second: Option<String>,
    },
    IncompatibleSchedulerClass {
        first: Option<BeamSchedulerClass>,
        second: Option<BeamSchedulerClass>,
    },
    IncompatibleStratum {
        first: BeamStratum,
        second: BeamStratum,
    },
    IncompatibleCodeEpoch {
        first: Option<Box<BeamCodeEpoch>>,
        second: Option<Box<BeamCodeEpoch>>,
    },
    SharedBinaryOwnerOverlap {
        group: String,
    },
    RelabeledJitSample,
    NegativeCounterDelta {
        previous: u64,
        current: u64,
    },
}

impl fmt::Display for BeamAggregationRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { found, expected } => {
                write!(
                    f,
                    "unsupported BEAM schema version {found} (expected {expected})"
                )
            }
            Self::IncompatibleRuntimeSource { first, second } => {
                write!(
                    f,
                    "incompatible BEAM runtime sources: '{first}' vs '{second}'"
                )
            }
            Self::IncompatibleMetricKind { first, second } => {
                write!(
                    f,
                    "cannot combine metric kinds '{}' and '{}'",
                    first.as_str(),
                    second.as_str()
                )
            }
            Self::NonAdditiveGauge => f.write_str("cannot sum two readings of a gauge"),
            Self::MismatchedExecIncarnation { first, second } => {
                write!(
                    f,
                    "incompatible BEAM exec incarnations: '{first}' vs '{second}'"
                )
            }
            Self::MissingIdentity { detail } => {
                write!(f, "missing BEAM lifetime identity: {detail}")
            }
            Self::IncompatiblePid { first, second } => {
                write!(f, "incompatible BEAM OS PIDs: {first:?} vs {second:?}")
            }
            Self::PidReuse {
                pid,
                first_start,
                second_start,
            } => write!(
                f,
                "rejected PID reuse for pid {pid}: start_ns {first_start:?} vs {second_start:?}"
            ),
            Self::IncompatibleNode { first, second } => {
                write!(f, "incompatible BEAM node names: {first:?} vs {second:?}")
            }
            Self::IncompatibleSchedulerClass { first, second } => {
                write!(f, "incompatible scheduler classes: {first:?} vs {second:?}")
            }
            Self::IncompatibleStratum { first, second } => {
                write!(
                    f,
                    "incompatible selection strata: '{}' vs '{}'",
                    first.as_str(),
                    second.as_str()
                )
            }
            Self::IncompatibleCodeEpoch { first, second } => {
                write!(f, "incompatible BEAM code epochs: {first:?} vs {second:?}")
            }
            Self::SharedBinaryOwnerOverlap { group } => {
                write!(
                    f,
                    "cannot sum shared refcounted binary owners in group '{group}'"
                )
            }
            Self::RelabeledJitSample => {
                f.write_str("cannot aggregate relabeled JIT samples with raw samples")
            }
            Self::NegativeCounterDelta { previous, current } => {
                write!(f, "rejected negative counter delta: {current} < {previous}")
            }
        }
    }
}

impl std::error::Error for BeamAggregationRejection {}

/// Checks whether two BEAM series metadata headers may be aggregated together.
///
/// # Errors
/// Returns a typed [`BeamAggregationRejection`] when any identity, epoch,
/// metric kind, stratum, shared-owner, or JIT-relabeling guard fails.
pub fn check_beam_pair_compatible(
    left: &BeamSeriesMeta,
    right: &BeamSeriesMeta,
) -> Result<(), BeamAggregationRejection> {
    if left.schema_version != BEAM_SIDECAR_SCHEMA_VERSION {
        return Err(BeamAggregationRejection::UnsupportedSchemaVersion {
            found: left.schema_version,
            expected: BEAM_SIDECAR_SCHEMA_VERSION,
        });
    }
    if right.schema_version != BEAM_SIDECAR_SCHEMA_VERSION {
        return Err(BeamAggregationRejection::UnsupportedSchemaVersion {
            found: right.schema_version,
            expected: BEAM_SIDECAR_SCHEMA_VERSION,
        });
    }
    if left.relabeled_jit || right.relabeled_jit {
        return Err(BeamAggregationRejection::RelabeledJitSample);
    }
    if left.runtime_source != right.runtime_source {
        return Err(BeamAggregationRejection::IncompatibleRuntimeSource {
            first: left.runtime_source.clone(),
            second: right.runtime_source.clone(),
        });
    }
    if left.metric_kind != right.metric_kind {
        return Err(BeamAggregationRejection::IncompatibleMetricKind {
            first: left.metric_kind,
            second: right.metric_kind,
        });
    }
    if left.metric_kind == BeamMetricKind::Gauge {
        return Err(BeamAggregationRejection::NonAdditiveGauge);
    }
    if left.node.exec_incarnation.trim().is_empty() || right.node.exec_incarnation.trim().is_empty()
    {
        return Err(BeamAggregationRejection::MissingIdentity {
            detail: "exec_incarnation must be non-empty",
        });
    }
    if left.node.exec_incarnation != right.node.exec_incarnation {
        return Err(BeamAggregationRejection::MismatchedExecIncarnation {
            first: left.node.exec_incarnation.clone(),
            second: right.node.exec_incarnation.clone(),
        });
    }
    if left.node.os_pid != right.node.os_pid {
        return Err(BeamAggregationRejection::IncompatiblePid {
            first: left.node.os_pid,
            second: right.node.os_pid,
        });
    }
    if left.node.os_pid.is_some() && left.node.os_start_ns != right.node.os_start_ns {
        return Err(BeamAggregationRejection::PidReuse {
            pid: left.node.os_pid.unwrap_or_default(),
            first_start: left.node.os_start_ns,
            second_start: right.node.os_start_ns,
        });
    }
    if left.node.node_name != right.node.node_name {
        return Err(BeamAggregationRejection::IncompatibleNode {
            first: left.node.node_name.clone(),
            second: right.node.node_name.clone(),
        });
    }
    if left.scheduler_class != right.scheduler_class {
        return Err(BeamAggregationRejection::IncompatibleSchedulerClass {
            first: left.scheduler_class,
            second: right.scheduler_class,
        });
    }
    if left.stratum != right.stratum {
        return Err(BeamAggregationRejection::IncompatibleStratum {
            first: left.stratum,
            second: right.stratum,
        });
    }
    if left.code_epoch != right.code_epoch {
        return Err(BeamAggregationRejection::IncompatibleCodeEpoch {
            first: left.code_epoch.clone().map(Box::new),
            second: right.code_epoch.clone().map(Box::new),
        });
    }
    if let (Some(g1), Some(g2)) = (&left.shared_owner_group, &right.shared_owner_group)
        && g1 == g2
    {
        return Err(BeamAggregationRejection::SharedBinaryOwnerOverlap { group: g1.clone() });
    }
    Ok(())
}

/// Computes a checked monotonic counter delta, rejecting negative resets/wraparound
/// and missing, differing, or reused VM identities.
///
/// # Errors
/// Returns [`BeamAggregationRejection`] on missing identity, differing node/PID/exec
/// incarnation, PID reuse, or `current < previous`.
pub fn checked_counter_delta(
    prev_node: &BeamNodeIdentity,
    cur_node: &BeamNodeIdentity,
    previous: u64,
    current: u64,
) -> Result<u64, BeamAggregationRejection> {
    if prev_node.exec_incarnation.trim().is_empty() || cur_node.exec_incarnation.trim().is_empty() {
        return Err(BeamAggregationRejection::MissingIdentity {
            detail: "exec_incarnation must be non-empty",
        });
    }
    if prev_node.exec_incarnation != cur_node.exec_incarnation {
        return Err(BeamAggregationRejection::MismatchedExecIncarnation {
            first: prev_node.exec_incarnation.clone(),
            second: cur_node.exec_incarnation.clone(),
        });
    }
    let (Some(pid_l), Some(pid_r)) = (prev_node.os_pid, cur_node.os_pid) else {
        return Err(BeamAggregationRejection::MissingIdentity {
            detail: "os_pid is required for counter deltas",
        });
    };
    if pid_l != pid_r {
        return Err(BeamAggregationRejection::IncompatiblePid {
            first: Some(pid_l),
            second: Some(pid_r),
        });
    }
    if prev_node.os_start_ns.is_none() || cur_node.os_start_ns.is_none() {
        return Err(BeamAggregationRejection::MissingIdentity {
            detail: "os_start_ns is required for counter deltas",
        });
    }
    if prev_node.os_start_ns != cur_node.os_start_ns {
        return Err(BeamAggregationRejection::PidReuse {
            pid: pid_l,
            first_start: prev_node.os_start_ns,
            second_start: cur_node.os_start_ns,
        });
    }
    if prev_node.node_name != cur_node.node_name {
        return Err(BeamAggregationRejection::IncompatibleNode {
            first: prev_node.node_name.clone(),
            second: cur_node.node_name.clone(),
        });
    }
    current
        .checked_sub(previous)
        .ok_or(BeamAggregationRejection::NegativeCounterDelta { previous, current })
}

/// Limits enforced by the bounded streaming BEAM sidecar reader (zero `mmap`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SidecarLimits {
    pub max_line_bytes: usize,
    pub max_records: usize,
    pub max_total_bytes: u64,
}

impl Default for SidecarLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: MAX_SIDECAR_LINE_BYTES,
            max_records: MAX_SIDECAR_RECORDS,
            max_total_bytes: MAX_SIDECAR_BYTES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeamSidecarRecord {
    pub schema_version: u32,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// OTP monotonic time may be negative. Keep the VM clock's signed value intact.
    pub monotonic_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_class: Option<BeamSchedulerClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_incarnation: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_fields: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SidecarReadResult {
    pub records: Vec<BeamSidecarRecord>,
    pub truncated_tail_dropped: bool,
    pub degraded_unknown_fields: Vec<String>,
    pub bytes_read: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SidecarReadError {
    Io(String),
    LineTooLong {
        line: usize,
        limit: usize,
    },
    TooManyRecords {
        limit: usize,
    },
    TooManyBytes {
        limit: u64,
    },
    InvalidJson {
        line: usize,
        detail: String,
    },
    UnsupportedSchemaVersion {
        line: usize,
        found: u32,
        expected: u32,
    },
    MissingField {
        line: usize,
        field: &'static str,
    },
}

impl fmt::Display for SidecarReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "sidecar I/O error: {msg}"),
            Self::LineTooLong { line, limit } => {
                write!(f, "sidecar line {line} exceeded {limit} bytes")
            }
            Self::TooManyRecords { limit } => {
                write!(f, "sidecar exceeded {limit} records")
            }
            Self::TooManyBytes { limit } => {
                write!(f, "sidecar exceeded {limit} bytes")
            }
            Self::InvalidJson { line, detail } => {
                write!(f, "invalid JSON on sidecar line {line}: {detail}")
            }
            Self::UnsupportedSchemaVersion {
                line,
                found,
                expected,
            } => write!(
                f,
                "unsupported schema_version {found} on sidecar line {line} (expected {expected})"
            ),
            Self::MissingField { line, field } => {
                write!(f, "missing required field '{field}' on sidecar line {line}")
            }
        }
    }
}

impl std::error::Error for SidecarReadError {}

const KNOWN_SIDECAR_FIELDS: &[&str] = &[
    "schema_version",
    "kind",
    "monotonic_ns",
    "value",
    "unit",
    "pid",
    "scheduler_class",
    "exec_incarnation",
];

/// Reads a BEAM JSONL sidecar from disk using bounded streaming I/O (no `mmap`).
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, limit, schema, or non-EOF malformed JSON errors.
pub fn read_sidecar_path(
    path: &Path,
    limits: SidecarLimits,
) -> Result<SidecarReadResult, SidecarReadError> {
    let file = std::fs::File::open(path).map_err(|err| SidecarReadError::Io(err.to_string()))?;
    read_sidecar_reader(file, limits)
}

/// Reads a BEAM JSONL sidecar from any [`Read`] source with explicit byte, line, and record
/// bounds. Tolerates an EOF-truncated trailing line (marking `truncated_tail_dropped = true`),
/// and preserves unknown optional field names explicitly in `degraded_unknown_fields`.
/// Missing numeric fields remain `None` (never defaulted to `0`).
///
/// # Errors
/// Returns [`SidecarReadError`] on limit violations, invalid non-EOF JSON, missing required
/// fields, or unsupported `schema_version`.
pub fn read_sidecar_reader<R: Read>(
    reader: R,
    limits: SidecarLimits,
) -> Result<SidecarReadResult, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::<u8>::new();
    let mut records = Vec::new();
    let mut unknown_set = BTreeSet::new();
    let mut bytes_read = 0_u64;
    let mut line_no = 0_usize;
    let mut truncated_tail_dropped = false;

    loop {
        line_buf.clear();
        let read_len =
            read_bounded_line(&mut buf, &mut line_buf, limits.max_line_bytes, line_no + 1)?;
        if read_len == 0 {
            break;
        }
        line_no += 1;
        bytes_read =
            bytes_read
                .checked_add(read_len as u64)
                .ok_or(SidecarReadError::TooManyBytes {
                    limit: limits.max_total_bytes,
                })?;
        if bytes_read > limits.max_total_bytes {
            return Err(SidecarReadError::TooManyBytes {
                limit: limits.max_total_bytes,
            });
        }
        let has_newline = line_buf.ends_with(b"\n");
        while line_buf.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
            line_buf.pop();
        }
        if line_buf.is_empty() {
            continue;
        }
        let parsed_val: Value = match serde_json::from_slice(&line_buf) {
            Ok(val) => val,
            Err(err) => {
                if !has_newline {
                    truncated_tail_dropped = true;
                    break;
                }
                return Err(SidecarReadError::InvalidJson {
                    line: line_no,
                    detail: err.to_string(),
                });
            }
        };
        if records.len() >= limits.max_records {
            return Err(SidecarReadError::TooManyRecords {
                limit: limits.max_records,
            });
        }
        let rec = parse_sidecar_value(parsed_val, line_no)?;
        for name in &rec.unknown_fields {
            unknown_set.insert(name.clone());
        }
        records.push(rec);
    }

    Ok(SidecarReadResult {
        records,
        truncated_tail_dropped,
        degraded_unknown_fields: unknown_set.into_iter().collect(),
        bytes_read,
    })
}

pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_line_bytes: usize,
    line_no: usize,
) -> Result<usize, SidecarReadError> {
    let mut total = 0_usize;
    loop {
        let available = reader
            .fill_buf()
            .map_err(|err| SidecarReadError::Io(err.to_string()))?;
        if available.is_empty() {
            return Ok(total);
        }
        let (consumed, found_nl) = match available.iter().position(|&b| b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (available.len(), false),
        };
        let next_total = total
            .checked_add(consumed)
            .ok_or(SidecarReadError::LineTooLong {
                line: line_no,
                limit: max_line_bytes,
            })?;
        if next_total > max_line_bytes {
            return Err(SidecarReadError::LineTooLong {
                line: line_no,
                limit: max_line_bytes,
            });
        }
        out.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        total = next_total;
        if found_nl {
            return Ok(total);
        }
    }
}

fn opt_i64(
    map: &serde_json::Map<String, Value>,
    field: &'static str,
    line_no: usize,
) -> Result<Option<i64>, SidecarReadError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| SidecarReadError::InvalidJson {
                line: line_no,
                detail: format!("invalid {field}: expected i64 or null"),
            }),
    }
}

fn opt_u64(
    map: &serde_json::Map<String, Value>,
    field: &'static str,
    line_no: usize,
) -> Result<Option<u64>, SidecarReadError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| SidecarReadError::InvalidJson {
                line: line_no,
                detail: format!("invalid {field}: expected u64 or null"),
            }),
    }
}

fn opt_str(
    map: &serde_json::Map<String, Value>,
    field: &'static str,
    line_no: usize,
) -> Result<Option<String>, SidecarReadError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            v.as_str()
                .map(|s| Some(s.to_owned()))
                .ok_or_else(|| SidecarReadError::InvalidJson {
                    line: line_no,
                    detail: format!("invalid {field}: expected string or null"),
                })
        }
    }
}

fn parse_sidecar_value(val: Value, line_no: usize) -> Result<BeamSidecarRecord, SidecarReadError> {
    let Value::Object(map) = val else {
        return Err(SidecarReadError::InvalidJson {
            line: line_no,
            detail: "expected JSON object".to_owned(),
        });
    };
    let schema_version = map.get("schema_version").and_then(Value::as_u64).ok_or(
        SidecarReadError::MissingField {
            line: line_no,
            field: "schema_version",
        },
    )?;
    let schema_version =
        u32::try_from(schema_version).map_err(|_| SidecarReadError::UnsupportedSchemaVersion {
            line: line_no,
            found: u32::MAX,
            expected: BEAM_SIDECAR_SCHEMA_VERSION,
        })?;
    if schema_version != BEAM_SIDECAR_SCHEMA_VERSION {
        return Err(SidecarReadError::UnsupportedSchemaVersion {
            line: line_no,
            found: schema_version,
            expected: BEAM_SIDECAR_SCHEMA_VERSION,
        });
    }
    let kind = map
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or(SidecarReadError::MissingField {
            line: line_no,
            field: "kind",
        })?
        .to_owned();
    let monotonic_ns = opt_i64(&map, "monotonic_ns", line_no)?;
    let value = opt_u64(&map, "value", line_no)?;
    let unit = opt_str(&map, "unit", line_no)?;
    let pid = opt_str(&map, "pid", line_no)?;
    let scheduler_class = match map.get("scheduler_class") {
        None | Some(Value::Null) => None,
        Some(v) => Some(serde_json::from_value(v.clone()).map_err(|err| {
            SidecarReadError::InvalidJson {
                line: line_no,
                detail: format!("invalid scheduler_class: {err}"),
            }
        })?),
    };
    let exec_incarnation = opt_str(&map, "exec_incarnation", line_no)?;
    let mut unknown_fields: Vec<String> = map
        .keys()
        .filter(|k| !KNOWN_SIDECAR_FIELDS.contains(&k.as_str()))
        .cloned()
        .collect();
    unknown_fields.sort();
    Ok(BeamSidecarRecord {
        schema_version,
        kind,
        monotonic_ns,
        value,
        unit,
        pid,
        scheduler_class,
        exec_incarnation,
        unknown_fields,
    })
}

/// Convenience helper for converting `io::Error` when inspecting sidecar paths.
#[must_use]
pub fn sidecar_io_error(err: &io::Error) -> SidecarReadError {
    SidecarReadError::Io(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta(kind: BeamMetricKind) -> BeamSeriesMeta {
        BeamSeriesMeta {
            schema_version: BEAM_SIDECAR_SCHEMA_VERSION,
            runtime_source: "hotlap_beam".to_owned(),
            metric_kind: kind,
            node: BeamNodeIdentity {
                node_name: Some("my_app@localhost".to_owned()),
                exec_incarnation: "inc-1".to_owned(),
                os_pid: Some(1234),
                os_start_ns: Some(100),
                otp_release: Some("29".to_owned()),
                erts_version: Some("17.1.3".to_owned()),
                jit_mode: Some("jit:ns".to_owned()),
            },
            scheduler_class: Some(BeamSchedulerClass::Normal),
            stratum: BeamStratum::AllProcesses,
            code_epoch: Some(BeamCodeEpoch {
                module: "bench".to_owned(),
                version: Some("1".to_owned()),
                md5_hex: None,
            }),
            shared_owner_group: None,
            relabeled_jit: false,
            unknown_fields: Vec::new(),
        }
    }

    #[test]
    fn rejects_incompatible_beam_aggregations() {
        let counter = sample_meta(BeamMetricKind::Counter);
        let gauge = sample_meta(BeamMetricKind::Gauge);

        assert_eq!(
            check_beam_pair_compatible(&gauge, &gauge),
            Err(BeamAggregationRejection::NonAdditiveGauge)
        );
        assert!(matches!(
            check_beam_pair_compatible(&counter, &gauge),
            Err(BeamAggregationRejection::IncompatibleMetricKind { .. })
        ));

        let mut reused = counter.clone();
        reused.node.os_start_ns = Some(999);
        assert!(matches!(
            check_beam_pair_compatible(&counter, &reused),
            Err(BeamAggregationRejection::PidReuse { pid: 1234, .. })
        ));

        let mut other_inc = counter.clone();
        other_inc.node.exec_incarnation = "inc-2".to_owned();
        other_inc.node.os_pid = Some(5678);
        assert!(matches!(
            check_beam_pair_compatible(&counter, &other_inc),
            Err(BeamAggregationRejection::MismatchedExecIncarnation { .. })
        ));

        let mut shared_a = counter.clone();
        shared_a.shared_owner_group = Some("refc-bin-42".to_owned());
        let mut shared_b = shared_a.clone();
        shared_b.shared_owner_group = Some("refc-bin-42".to_owned());
        assert_eq!(
            check_beam_pair_compatible(&shared_a, &shared_b),
            Err(BeamAggregationRejection::SharedBinaryOwnerOverlap {
                group: "refc-bin-42".to_owned()
            })
        );

        let mut relabeled = counter.clone();
        relabeled.relabeled_jit = true;
        assert_eq!(
            check_beam_pair_compatible(&counter, &relabeled),
            Err(BeamAggregationRejection::RelabeledJitSample)
        );

        let mut other_stratum = counter.clone();
        other_stratum.stratum = BeamStratum::TopN;
        assert!(matches!(
            check_beam_pair_compatible(&counter, &other_stratum),
            Err(BeamAggregationRejection::IncompatibleStratum { .. })
        ));

        let mut other_epoch = counter.clone();
        other_epoch.code_epoch = Some(BeamCodeEpoch {
            module: "bench".to_owned(),
            version: Some("2".to_owned()),
            md5_hex: None,
        });
        assert!(matches!(
            check_beam_pair_compatible(&counter, &other_epoch),
            Err(BeamAggregationRejection::IncompatibleCodeEpoch { .. })
        ));
    }

    #[test]
    fn counter_delta_rejects_negative_and_pid_reuse() {
        let a = sample_meta(BeamMetricKind::Counter).node;
        assert_eq!(checked_counter_delta(&a, &a, 100, 145), Ok(45));
        assert_eq!(
            checked_counter_delta(&a, &a, 145, 100),
            Err(BeamAggregationRejection::NegativeCounterDelta {
                previous: 145,
                current: 100
            })
        );
        let mut reused = a.clone();
        reused.os_start_ns = Some(200);
        assert!(matches!(
            checked_counter_delta(&a, &reused, 100, 200),
            Err(BeamAggregationRejection::PidReuse { pid: 1234, .. })
        ));
        let mut other_pid = a.clone();
        other_pid.os_pid = Some(9999);
        assert!(matches!(
            checked_counter_delta(&a, &other_pid, 100, 145),
            Err(BeamAggregationRejection::IncompatiblePid {
                first: Some(1234),
                second: Some(9999)
            })
        ));
        let mut other_node = a.clone();
        other_node.node_name = Some("other@localhost".to_owned());
        assert!(matches!(
            checked_counter_delta(&a, &other_node, 100, 145),
            Err(BeamAggregationRejection::IncompatibleNode { .. })
        ));
        let mut empty_inc = a.clone();
        empty_inc.exec_incarnation.clear();
        assert!(matches!(
            checked_counter_delta(&empty_inc, &empty_inc, 100, 145),
            Err(BeamAggregationRejection::MissingIdentity { .. })
        ));
        let mut no_start = a.clone();
        no_start.os_start_ns = None;
        assert!(matches!(
            checked_counter_delta(&no_start, &no_start, 100, 145),
            Err(BeamAggregationRejection::MissingIdentity { .. })
        ));
    }

    #[test]
    fn sidecar_reader_rejects_bad_field_types_and_accepts_null_and_tail_at_limit() {
        let bad = "{\"schema_version\":1,\"kind\":\"reductions\",\"value\":-5}\n";
        assert!(matches!(
            read_sidecar_reader(bad.as_bytes(), SidecarLimits::default()),
            Err(SidecarReadError::InvalidJson { line: 1, .. })
        ));
        let bad_mono = "{\"schema_version\":1,\"kind\":\"reductions\",\"monotonic_ns\":\"bad\"}\n";
        assert!(matches!(
            read_sidecar_reader(bad_mono.as_bytes(), SidecarLimits::default()),
            Err(SidecarReadError::InvalidJson { line: 1, .. })
        ));
        let null_class =
            "{\"schema_version\":1,\"kind\":\"reductions\",\"scheduler_class\":null}\n";
        let ok = read_sidecar_reader(null_class.as_bytes(), SidecarLimits::default()).unwrap();
        assert_eq!(ok.records[0].scheduler_class, None);
        let at_limit =
            "{\"schema_version\":1,\"kind\":\"a\"}\n{\"schema_version\":1,\"kind\":\"partial";
        let capped = read_sidecar_reader(
            at_limit.as_bytes(),
            SidecarLimits {
                max_records: 1,
                ..SidecarLimits::default()
            },
        )
        .unwrap();
        assert_eq!(capped.records.len(), 1);
        assert!(capped.truncated_tail_dropped);
    }

    #[test]
    fn sidecar_reader_handles_unknown_fields_missing_values_truncation_and_limits() {
        let jsonl = concat!(
            r#"{"schema_version":1,"kind":"process_sample","pid":"<0.10.0>","future_a":123,"future_b":"x"}"#,
            "\n",
            r#"{"schema_version":1,"kind":"reductions","value":42,"unit":"reductions","scheduler_class":"normal"}"#,
            "\n",
            r#"{"schema_version":1,"kind":"partial_tail""#
        );
        let res = read_sidecar_reader(jsonl.as_bytes(), SidecarLimits::default()).unwrap();
        assert_eq!(res.records.len(), 2);
        assert!(res.truncated_tail_dropped);
        assert_eq!(
            res.degraded_unknown_fields,
            vec!["future_a".to_owned(), "future_b".to_owned()]
        );
        // Missing numeric data never becomes 0.
        assert_eq!(res.records[0].value, None);
        assert_eq!(res.records[0].monotonic_ns, None);
        assert_eq!(res.records[1].value, Some(42));

        // Newline-terminated malformed JSON is a hard error.
        let bad = "{\"schema_version\":1,\"kind\":\"bad\"\n";
        assert!(matches!(
            read_sidecar_reader(bad.as_bytes(), SidecarLimits::default()),
            Err(SidecarReadError::InvalidJson { line: 1, .. })
        ));

        // Limits enforced strictly.
        let tiny_line = SidecarLimits {
            max_line_bytes: 16,
            ..SidecarLimits::default()
        };
        assert!(matches!(
            read_sidecar_reader(jsonl.as_bytes(), tiny_line),
            Err(SidecarReadError::LineTooLong { line: 1, limit: 16 })
        ));
        let tiny_recs = SidecarLimits {
            max_records: 1,
            ..SidecarLimits::default()
        };
        assert!(matches!(
            read_sidecar_reader(jsonl.as_bytes(), tiny_recs),
            Err(SidecarReadError::TooManyRecords { limit: 1 })
        ));
    }

    #[test]
    fn sidecar_reader_preserves_negative_otp_monotonic_time() {
        let jsonl = r#"{"schema_version":1,"kind":"process_sample","monotonic_ns":-987654321,"pid":"<0.10.0>"}"#;
        let parsed = read_sidecar_reader(jsonl.as_bytes(), SidecarLimits::default()).unwrap();
        assert_eq!(parsed.records[0].monotonic_ns, Some(-987_654_321));
    }

    #[test]
    fn metadata_serializes_deterministically() {
        let meta = sample_meta(BeamMetricKind::Counter);
        let first = serde_json::to_string(&meta).unwrap();
        let roundtrip: BeamSeriesMeta = serde_json::from_str(&first).unwrap();
        let second = serde_json::to_string(&roundtrip).unwrap();
        assert_eq!(first, second);
    }
}
