use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::artifacts::ArtifactLayout;
use crate::beam::capture::{
    BEAM_SIDECAR_SCHEMA_VERSION, BeamMetricKind, BeamNodeIdentity, BeamSchedulerClass,
    BeamSeriesMeta, BeamStratum, SidecarLimits, SidecarReadError, read_bounded_line,
};
use crate::beam::symbols::{escape_folded_frame, escape_terminal, parse_beam_symbol};
use crate::capture::{
    CAPTURE_SCHEMA_VERSION, CaptureRecord, ClockDomain, CollectionMethod, CollectorSource,
    CoverageInfo, CoverageStatus, ExecutionUnit, MeasurementQuantity, MeasurementSeries,
    MeasurementUnit, ProcessLifetime, SeriesObservation, StackCaptureMode, StackInfo,
    SymbolizationState, TimeWindow, Uncertainty,
};
use crate::flamegraph::render::FlamegraphLane;
use crate::flamegraph::{
    BuiltinFlamegraphRenderer, FlamegraphRenderer, FlamegraphRequest, MultiLaneFlamegraphRequest,
};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamProcessSummary {
    pub pid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_call: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_function: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    pub sample_count: u64,
    pub reduction_delta: u64,
    #[serde(default)]
    pub reduction_counter_resets: u64,
    pub peak_mailbox_depth: u64,
    pub last_mailbox_depth: u64,
    pub peak_memory_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamSchedulerSummary {
    pub scheduler_class: BeamSchedulerClass,
    pub scheduler_count: u64,
    pub busy_ticks: u64,
    pub wait_ticks: u64,
    pub aux_ticks: u64,
    pub gc_ticks: u64,
    pub nif_ticks: u64,
    #[serde(default)]
    pub counter_resets: u64,
    #[serde(default)]
    pub measured_intervals: u64,
    #[serde(default)]
    pub accounted_ticks: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamMemorySummary {
    pub latest_total_bytes: u64,
    pub peak_total_bytes: u64,
    pub latest_processes_bytes: Option<u64>,
    pub latest_system_bytes: Option<u64>,
    pub latest_atom_bytes: Option<u64>,
    pub latest_binary_bytes: Option<u64>,
    pub latest_code_bytes: Option<u64>,
    pub latest_ets_bytes: Option<u64>,
    pub gc_count_delta: u64,
    pub gc_words_delta: u64,
    #[serde(default)]
    pub gc_counter_resets: u64,
    #[serde(default)]
    pub gc_intervals: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_bytes: Option<u64>,
    #[serde(default)]
    pub binary_holders: Vec<BeamBinaryHolderSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refc_binary_holders: Option<BeamRefcBinarySummary>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamBinaryHolderSummary {
    pub pid: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_owner_group: Option<String>,
}

/// Candidate metadata scoped to a VM incarnation. An allocation ID can be reused.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamRefcBinarySummary {
    pub snapshots: u64,
    pub skipped_processes: u64,
    pub truncated_processes: u64,
    pub truncated_entries: u64,
    pub latest_binaries: Vec<BeamRefcBinary>,
    pub latest_unique_bytes: u64,
    pub latest_holder_reference_bytes: u64,
    pub repeated_candidates: u64,
    pub newly_observed_candidates: u64,
    pub no_longer_observed_after_gc: u64,
    pub no_longer_observed_without_gc: u64,
    pub no_longer_observed_unknown: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamRefcBinary {
    pub id: String,
    pub bytes: u64,
    pub holders: BTreeSet<String>,
}

#[derive(Deserialize)]
struct RefcBinarySnapshot {
    entries: Vec<RefcBinaryEntry>,
    skipped_processes: u64,
    truncated_processes: u64,
    truncated_entries: u64,
}

#[derive(Deserialize)]
struct RefcBinaryEntry {
    id: String,
    pid: String,
    bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamEtsSummary {
    pub table: String,
    pub max_size: u64,
    pub max_memory_words: u64,
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeamReport {
    pub schema_version: u32,
    pub node: BeamNodeIdentity,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub word_size_bytes: Option<u8>,
    #[serde(default)]
    pub exit_status: Option<i32>,
    #[serde(default)]
    pub has_header: bool,
    #[serde(default)]
    pub has_footer: bool,
    #[serde(default)]
    pub memory_records: u64,
    #[serde(default)]
    pub start_wall_ns: Option<u64>,
    #[serde(default)]
    pub end_wall_ns: Option<u64>,
    #[serde(default)]
    pub identity_gaps: u64,
    pub samples_observed: u64,
    pub process_records: u64,
    pub dropped_procs: u64,
    pub truncated_tail_dropped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub degraded_unknown_fields: Vec<String>,
    pub first_monotonic_ns: Option<i128>,
    pub last_monotonic_ns: Option<i128>,
    pub processes: Vec<BeamProcessSummary>,
    pub schedulers: Vec<BeamSchedulerSummary>,
    pub memory: BeamMemorySummary,
    pub ets_tables: Vec<BeamEtsSummary>,
    #[serde(skip)]
    pub stacks_folded: String,
    #[serde(skip)]
    pub busy_folded: String,
    #[serde(skip)]
    pub scheduled_folded: String,
}

impl BeamReport {
    /// Renders a Tokio-style human-readable scheduling, stack, and memory summary.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        let node = self.node.node_name.as_deref().unwrap_or("unknown");
        let otp = self.node.otp_release.as_deref().unwrap_or("?");
        let erts = self.node.erts_version.as_deref().unwrap_or("?");
        let jit = self.node.jit_mode.as_deref().unwrap_or("?");
        let [node, otp, erts, jit] = [node, otp, erts, jit].map(escape_terminal);
        let _ = writeln!(
            out,
            "BEAM runtime report (node={node}, otp={otp}, erts={erts}, jit={jit})"
        );
        let _ = writeln!(
            out,
            "  samples: {} process_records: {} dropped_procs: {} truncated_tail: {}",
            self.samples_observed,
            self.process_records,
            self.dropped_procs,
            self.truncated_tail_dropped
        );
        if !self.degraded_unknown_fields.is_empty() {
            let _ = writeln!(
                out,
                "  unknown optional fields preserved: {}",
                escape_terminal(&self.degraded_unknown_fields.join(", "))
            );
        }
        let _ = writeln!(
            out,
            "\nTop processes (by reduction delta, then peak mailbox gauge):"
        );
        for proc in self.processes.iter().take(12) {
            let label = proc
                .registered_name
                .as_deref()
                .or(proc.initial_call.as_deref())
                .unwrap_or("-");
            let func = proc.last_function.as_deref().unwrap_or("-");
            let status = proc.last_status.as_deref().unwrap_or("-");
            let (label, func, status) = (
                escape_terminal(label),
                escape_terminal(func),
                escape_terminal(status),
            );
            let _ = writeln!(
                out,
                "  {} ({label}) reds+={} mailbox_peak={} mailbox_last={} mem_peak={}B status={status} fn={func}",
                escape_terminal(&proc.pid),
                proc.reduction_delta,
                proc.peak_mailbox_depth,
                proc.last_mailbox_depth,
                proc.peak_memory_bytes
            );
        }
        if !self.schedulers.is_empty() {
            let _ = writeln!(
                out,
                "\nSchedulers by class (msacc ticks, non-comparable across hosts):"
            );
            for sched in &self.schedulers {
                let _ = writeln!(
                    out,
                    "  {} (n={}) busy={} wait={} aux={} gc={} nif={} accounted={} intervals={} resets={}",
                    sched.scheduler_class.as_str(),
                    sched.scheduler_count,
                    sched.busy_ticks,
                    sched.wait_ticks,
                    sched.aux_ticks,
                    sched.gc_ticks,
                    sched.nif_ticks,
                    sched.accounted_ticks,
                    sched.measured_intervals,
                    sched.counter_resets
                );
            }
        }
        if self.schedulers.is_empty() {
            out.push_str(
                "\nScheduler accounting unavailable. No scheduler counters were exported.\n",
            );
        } else {
            out.push_str("  GC and NIF ticks are included in busy ticks. These counters cannot establish per-process wake-to-run delay.\n");
        }
        self.write_memory(&mut out);
        out
    }

    fn write_memory(&self, out: &mut String) {
        if self.memory_records == 0 {
            out.push_str("\nERTS memory unavailable. No memory snapshots were recorded.\n");
            return;
        }
        let m = &self.memory;
        let _ = writeln!(
            out,
            "\nERTS memory (latest/peak total={}B / {}B; separate from native heap):",
            m.latest_total_bytes, m.peak_total_bytes
        );
        for (category, value) in [
            ("processes", m.latest_processes_bytes),
            ("system", m.latest_system_bytes),
            ("atom", m.latest_atom_bytes),
            ("binary", m.latest_binary_bytes),
            ("code", m.latest_code_bytes),
            ("ets", m.latest_ets_bytes),
        ] {
            if let Some(bytes) = value {
                let _ = writeln!(out, "  {category}={bytes}B");
            }
        }
        if let (Some(blocks), Some(carriers)) = (m.block_bytes, m.carrier_bytes) {
            let _ = writeln!(out, "  binary_alloc blocks={blocks}B carriers={carriers}B");
            if blocks > carriers {
                out.push_str(
                    "  Inconsistent allocator snapshot. Blocks exceed carrier capacity.\n",
                );
            }
        }
        if m.gc_intervals > 0 {
            let _ = writeln!(
                out,
                "  GC deltas count+={} words+={} intervals={} resets={}",
                m.gc_count_delta, m.gc_words_delta, m.gc_intervals, m.gc_counter_resets
            );
        } else {
            let _ = writeln!(
                out,
                "  GC deltas unavailable. No comparable intervals. Resets={}",
                m.gc_counter_resets
            );
        }
        if let Some(holders) = &m.refc_binary_holders {
            let _ = writeln!(
                out,
                "  Refc binary candidates ({} snapshots): latest {} distinct ID/size pairs, {}B unique, {}B across holder references. ERTS total comes from VM memory snapshots.",
                holders.snapshots,
                holders.latest_binaries.len(),
                holders.latest_unique_bytes,
                holders.latest_holder_reference_bytes
            );
            let _ = writeln!(
                out,
                "  Candidate observations: repeated={}, newly observed={}, absent after GC={}, absent without GC={}, absent with uncertain coverage or GC={}",
                holders.repeated_candidates,
                holders.newly_observed_candidates,
                holders.no_longer_observed_after_gc,
                holders.no_longer_observed_without_gc,
                holders.no_longer_observed_unknown
            );
            let _ = writeln!(
                out,
                "  Holder collection skipped {} process inspections and truncated {} entries across {} process inspections.",
                holders.skipped_processes, holders.truncated_entries, holders.truncated_processes
            );
        }
        if !self.ets_tables.is_empty() {
            let _ = writeln!(out, "\nETS tables (bounded snapshot):");
            for t in self.ets_tables.iter().take(10) {
                let _ = writeln!(
                    out,
                    "  {} size_max={} memory_words_max={}",
                    escape_terminal(&t.table),
                    t.max_size,
                    t.max_memory_words
                );
            }
        }
    }

    /// Converts the parsed BEAM report into a validated Hot Lap [`CaptureRecord`].
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn to_capture_record(&self, capture_id: &str, started_at_unix_ms: u128) -> CaptureRecord {
        let mut series = Vec::new();
        let total_reds: u64 = self
            .processes
            .iter()
            .fold(0_u64, |acc, p| acc.saturating_add(p.reduction_delta));
        let coverage_status = if self.dropped_procs > 0
            || self.truncated_tail_dropped
            || self.identity_gaps != 0
            || self
                .processes
                .iter()
                .any(|p| p.reduction_counter_resets > 0)
            || !self.has_header
            || !self.has_footer
        {
            CoverageStatus::Partial
        } else {
            CoverageStatus::Complete
        };
        let meta = |kind: BeamMetricKind| BeamSeriesMeta {
            schema_version: BEAM_SIDECAR_SCHEMA_VERSION,
            runtime_source: "hotlap_beam".to_owned(),
            metric_kind: kind,
            node: self.node.clone(),
            scheduler_class: None,
            stratum: BeamStratum::Sampled,
            code_epoch: None,
            shared_owner_group: None,
            relabeled_jit: false,
            unknown_fields: self.degraded_unknown_fields.clone(),
        };
        let proc_life = ProcessLifetime {
            lifetime_id: Some(self.node.exec_incarnation.clone()),
            pid: self.node.os_pid,
            ppid: None,
            executable: Some("beam.smp".to_owned()),
            start_ns: self.node.os_start_ns,
            exit_ns: None,
            exit_status: None,
        };
        series.push(MeasurementSeries {
            id: "beam_reductions".to_owned(),
            quantity: MeasurementQuantity::Reductions,
            unit: MeasurementUnit::Reductions,
            method: CollectionMethod::Sampled {
                mechanism: "hotlap_beam_process_info".to_owned(),
                frequency_hz: None,
                interval_ns: None,
            },
            source: CollectorSource {
                collector: "hotlap_beam".to_owned(),
                backend: None,
                runtime: Some("beam".to_owned()),
                scope: Some("processes".to_owned()),
                event: Some("reductions".to_owned()),
                tool_version: None,
            },
            window: capture_window(self.first_monotonic_ns, self.last_monotonic_ns),
            clock: ClockDomain::Monotonic {
                source: Some("erlang_monotonic_time_offset_2^63".to_owned()),
            },
            process: proc_life.clone(),
            execution_unit: ExecutionUnit::ProcessWide,
            stack: StackInfo {
                mode: StackCaptureMode::RuntimeFrames,
                symbolized: SymbolizationState::Complete,
                notes: vec![
                    "Logical BEAM process stack traces collected via process_info/2.".to_owned(),
                ],
            },
            uncertainty: Uncertainty::Unknown {
                reason: Some(
                    "periodic snapshot sampling; short-lived calls may be missed".to_owned(),
                ),
            },
            coverage: CoverageInfo {
                status: coverage_status,
                observed_records: Some(self.process_records),
                dropped_records: self.has_footer.then_some(self.dropped_procs),
                unresolved_frames: Some(0),
                total_value: Some(total_reds),
                notes: Vec::new(),
            },
            raw_refs: Vec::new(),
            observations: self
                .processes
                .iter()
                .filter(|p| p.reduction_delta > 0)
                .map(|p| SeriesObservation {
                    value: p.reduction_delta,
                    window: Some(capture_window(
                        self.first_monotonic_ns,
                        self.last_monotonic_ns,
                    )),
                    process: Some(proc_life.clone()),
                    execution_unit: Some(ExecutionUnit::BeamProcess {
                        pid: p.pid.clone(),
                        node: self.node.node_name.clone(),
                        registered_name: p.registered_name.clone(),
                    }),
                    stack: vec![format!("beam_process:{}", p.pid)],
                    raw_ref: None,
                    uncertainty: None,
                })
                .collect(),
            beam: Some(meta(BeamMetricKind::Counter)),
        });
        let mut samples = series[0].clone();
        if self.process_records == 0 {
            series.clear();
        }
        "beam_samples".clone_into(&mut samples.id);
        samples.quantity = MeasurementQuantity::SampleCount;
        samples.unit = MeasurementUnit::Samples;
        samples.source.event = Some("stack_samples".to_owned());
        samples.coverage.total_value = Some(self.process_records);
        samples.observations = self
            .stacks_folded
            .lines()
            .filter_map(|line| {
                let (frames, weight) = line.rsplit_once(' ')?;
                Some(SeriesObservation {
                    value: weight.parse().ok()?,
                    window: Some(samples.window.clone()),
                    process: Some(proc_life.clone()),
                    execution_unit: None,
                    stack: frames.split(';').map(str::to_owned).collect(),
                    raw_ref: None,
                    uncertainty: None,
                })
            })
            .collect();
        if self.process_records > 0 {
            series.push(samples);
        }
        if self.memory_records > 0 {
            series.push(MeasurementSeries {
                id: "beam_vm_memory_bytes".to_owned(),
                quantity: MeasurementQuantity::VmMemoryBytes,
                unit: MeasurementUnit::Bytes,
                method: CollectionMethod::Exact {
                    mechanism: "erlang_memory".to_owned(),
                },
                source: CollectorSource {
                    collector: "hotlap_beam".to_owned(),
                    backend: None,
                    runtime: Some("beam".to_owned()),
                    scope: Some("vm_memory".to_owned()),
                    event: None,
                    tool_version: None,
                },
                window: capture_window(self.first_monotonic_ns, self.last_monotonic_ns),
                clock: ClockDomain::Monotonic {
                    source: Some("erlang_monotonic_time_offset_2^63".to_owned()),
                },
                process: proc_life,
                execution_unit: ExecutionUnit::ProcessWide,
                stack: StackInfo {
                    mode: StackCaptureMode::None,
                    symbolized: SymbolizationState::NotApplicable,
                    notes: vec![
                    "ERTS allocator categories are separate from native malloc/heaptrack bytes."
                        .to_owned(),
                ],
                },
                uncertainty: Uncertainty::Exact,
                coverage: CoverageInfo {
                    status: if self.truncated_tail_dropped || !self.has_header || !self.has_footer {
                        CoverageStatus::Partial
                    } else {
                        CoverageStatus::Complete
                    },
                    observed_records: Some(self.memory_records),
                    dropped_records: self.has_footer.then_some(0),
                    unresolved_frames: None,
                    total_value: Some(self.memory.latest_total_bytes),
                    notes: Vec::new(),
                },
                raw_refs: Vec::new(),
                observations: Vec::new(),
                beam: Some(meta(BeamMetricKind::Gauge)),
            });
        }
        CaptureRecord {
            schema_version: CAPTURE_SCHEMA_VERSION,
            capture_id: capture_id.to_owned(),
            name: self.node.node_name.clone(),
            command: Vec::new(),
            cwd: None,
            platform: self
                .platform
                .clone()
                .unwrap_or_else(|| "unknown".to_owned()),
            started_at_unix_ms: self
                .start_wall_ns
                .map_or(started_at_unix_ms, |t| u128::from(t / 1_000_000)),
            ended_at_unix_ms: self
                .end_wall_ns
                .filter(|_| self.start_wall_ns.is_some())
                .map(|t| u128::from(t / 1_000_000)),
            exit_status: self.exit_status,
            record_target: "beam_sidecar".to_owned(),
            series,
            diagnostics: Vec::new(),
            legacy_manifest: None,
        }
    }
}

/// Parses a `hotlap_beam` JSONL sidecar file using bounded streaming I/O (zero `mmap`).
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, bound, schema, or non-EOF malformed JSON errors.
pub fn analyze_beam_sidecar_path(
    path: &Path,
    app_prefixes: &[&str],
    limits: SidecarLimits,
) -> Result<BeamReport, SidecarReadError> {
    let file = File::open(path).map_err(|err| SidecarReadError::Io(err.to_string()))?;
    analyze_beam_sidecar_reader(file, app_prefixes, limits)
}

#[derive(Default)]
struct ProcAccum {
    registered_name: Option<String>,
    initial_call: Option<String>,
    last_function: Option<String>,
    last_status: Option<String>,
    sample_count: u64,
    first_reds: Option<u64>,
    last_reds: u64,
    peak_mailbox: u64,
    last_mailbox: u64,
    peak_memory: u64,
    reduction_delta: u64,
    reduction_counter_resets: u64,
}

#[derive(Default)]
struct SchedAccum {
    ids: BTreeSet<u64>,
    previous_by_id: BTreeMap<u64, (u64, u64, u64, u64, u64)>,
    deltas: (u64, u64, u64, u64, u64),
    counter_resets: u64,
    measured_intervals: u64,
}

const KNOWN_KEYS: &[&str] = &[
    "schema_version",
    "kind",
    "exec_incarnation",
    "node",
    "os_pid",
    "otp_release",
    "erts_version",
    "jit_mode",
    "schedulers",
    "dirty_cpu",
    "dirty_io",
    "architecture",
    "platform",
    "word_size_bytes",
    "os_start_ns",
    "exit_status",
    "system_time_ns",
    "carrier_bytes",
    "block_bytes",
    "bytes",
    "shared_owner_group",
    "refc_binary_holders",
    "monotonic_ns",
    "pid",
    "registered_name",
    "initial_call",
    "current_function",
    "reductions",
    "message_queue_len",
    "memory_bytes",
    "status",
    "stack",
    "total",
    "processes",
    "system",
    "atom",
    "binary",
    "code",
    "ets",
    "gc_count",
    "gc_words",
    "table",
    "size",
    "memory_words",
    "scheduler_class",
    "scheduler_id",
    "busy",
    "wait",
    "aux",
    "gc",
    "nif",
    "samples_emitted",
    "dropped_procs",
];

#[derive(Default)]
struct IngestState {
    node: BeamNodeIdentity,
    platform: Option<String>,
    word_size_bytes: Option<u8>,
    exit_status: Option<i32>,
    saw_header: bool,
    saw_footer: bool,
    memory_records: u64,
    start_wall_ns: Option<u64>,
    end_wall_ns: Option<u64>,
    identity_gaps: u64,
    samples_observed: u64,
    process_records: u64,
    dropped_procs: u64,
    first_ns: Option<i128>,
    last_ns: Option<i128>,
    procs: BTreeMap<String, ProcAccum>,
    scheds: BTreeMap<String, SchedAccum>,
    memory: BeamMemorySummary,
    previous_gc: Option<(u64, u64)>,
    previous_holder_coverage: Option<bool>,
    ets: BTreeMap<String, (u64, u64)>,
    stacks: BTreeMap<String, u64>,
    busy_stacks: BTreeMap<String, u64>,
    sched_stacks: BTreeMap<String, u64>,
    unknown_fields: BTreeSet<String>,
}

fn capture_window(start: Option<i128>, end: Option<i128>) -> TimeWindow {
    // Offset signed OTP ticks by a fixed epoch, preserving order and elapsed
    // nanoseconds even when a capture crosses zero. Keep raw ticks in the report.
    let encode = |v: i128| u64::try_from(v - i128::from(i64::MIN)).ok();
    TimeWindow {
        start_ns: start.and_then(encode),
        end_ns: end.and_then(encode),
        ..TimeWindow::default()
    }
}

/// Parses a `hotlap_beam` JSONL sidecar from any [`Read`] source with explicit limits.
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, limit, schema, or non-EOF malformed JSON errors.
pub fn analyze_beam_sidecar_reader<R: Read>(
    reader: R,
    app_prefixes: &[&str],
    limits: SidecarLimits,
) -> Result<BeamReport, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut bytes_read = 0_u64;
    let mut line_no = 0_usize;
    let mut records_seen = 0_usize;
    let mut truncated_tail_dropped = false;
    let mut state = IngestState::default();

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
        let has_nl = line_buf.ends_with(b"\n");
        while line_buf.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
            line_buf.pop();
        }
        if line_buf.is_empty() {
            continue;
        }
        if records_seen >= limits.max_records {
            return Err(SidecarReadError::TooManyRecords {
                limit: limits.max_records,
            });
        }
        let value: Value = match serde_json::from_slice(&line_buf) {
            Ok(v) => v,
            Err(err) => {
                if !has_nl {
                    truncated_tail_dropped = true;
                    break;
                }
                return Err(SidecarReadError::InvalidJson {
                    line: line_no,
                    detail: err.to_string(),
                });
            }
        };
        records_seen += 1;
        ingest_value(&mut state, &value, line_no, app_prefixes)?;
    }

    Ok(finalize_report(state, truncated_tail_dropped))
}

fn ingest_value(
    state: &mut IngestState,
    val: &Value,
    line_no: usize,
    app_prefixes: &[&str],
) -> Result<(), SidecarReadError> {
    let Value::Object(map) = val else {
        return Err(SidecarReadError::InvalidJson {
            line: line_no,
            detail: "expected JSON object".to_owned(),
        });
    };
    let ver = map.get("schema_version").and_then(Value::as_u64).ok_or(
        SidecarReadError::MissingField {
            line: line_no,
            field: "schema_version",
        },
    )?;
    let ver = u32::try_from(ver).unwrap_or(u32::MAX);
    if ver != BEAM_SIDECAR_SCHEMA_VERSION {
        return Err(SidecarReadError::UnsupportedSchemaVersion {
            line: line_no,
            found: ver,
            expected: BEAM_SIDECAR_SCHEMA_VERSION,
        });
    }
    let kind = map
        .get("kind")
        .and_then(Value::as_str)
        .ok_or(SidecarReadError::MissingField {
            line: line_no,
            field: "kind",
        })?;
    validate_row(state, map, kind, line_no)?;
    for key in map.keys() {
        if !KNOWN_KEYS.contains(&key.as_str()) {
            state.unknown_fields.insert(key.clone());
        }
    }
    if let Some(mono) = map
        .get("monotonic_ns")
        .and_then(Value::as_i64)
        .map(i128::from)
    {
        state.first_ns = Some(state.first_ns.map_or(mono, |prev| prev.min(mono)));
        state.last_ns = Some(state.last_ns.map_or(mono, |prev| prev.max(mono)));
    }
    match kind {
        "header" => ingest_header(state, map),
        "process_sample" => ingest_process(state, map, app_prefixes),
        "memory_snapshot" => ingest_memory(state, map),
        "binary_holder" => ingest_binary_holder(state, map),
        "ets_snapshot" => ingest_ets(state, map),
        "scheduler_msacc" => ingest_msacc(state, map),
        "footer" => {
            state.saw_footer = true;
            state.exit_status = map
                .get("exit_status")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            if let Some(s) = map.get("samples_emitted").and_then(Value::as_u64) {
                state.samples_observed = state.samples_observed.max(s);
            }
            if let Some(d) = map.get("dropped_procs").and_then(Value::as_u64) {
                state.dropped_procs = state.dropped_procs.max(d);
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_row(
    state: &mut IngestState,
    row: &serde_json::Map<String, Value>,
    kind: &str,
    line: usize,
) -> Result<(), SidecarReadError> {
    let invalid = |detail: &str| SidecarReadError::InvalidJson {
        line,
        detail: detail.to_owned(),
    };
    if state.saw_footer || (kind == "header" && (state.saw_header || line != 1)) {
        return Err(invalid("duplicate or misplaced BEAM boundary"));
    }
    let inc = row
        .get("exec_incarnation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let pid = row
        .get("os_pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let mono = row
        .get("monotonic_ns")
        .and_then(Value::as_i64)
        .map(i128::from);
    let wall = row.get("system_time_ns").and_then(Value::as_u64);
    if inc.is_none() || mono.is_none() || (matches!(kind, "header" | "footer") && pid.is_none()) {
        state.identity_gaps += 1;
    }
    if let Some(inc) = inc {
        if !state.node.exec_incarnation.is_empty() && state.node.exec_incarnation != inc {
            return Err(invalid("mixed BEAM VM incarnations"));
        }
        if state.node.exec_incarnation.is_empty() {
            inc.clone_into(&mut state.node.exec_incarnation);
        }
    }
    if pid.zip(state.node.os_pid).is_some_and(|(p, q)| p != q) {
        return Err(invalid("mixed BEAM OS PIDs"));
    }
    if state.saw_header && mono.zip(state.first_ns).is_some_and(|(t, start)| t < start) {
        return Err(invalid("observation precedes BEAM header"));
    }
    if kind == "header" {
        state.start_wall_ns = wall;
    } else if kind == "footer" {
        if mono.zip(state.last_ns).is_some_and(|(t, end)| t < end)
            || wall
                .zip(state.start_wall_ns)
                .is_some_and(|(t, start)| t < start)
        {
            return Err(invalid("inverted BEAM capture window"));
        }
        state.end_wall_ns = wall;
    }
    Ok(())
}

fn ingest_header(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
    state.saw_header = true;
    state.platform = map
        .get("platform")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| Some("unknown".to_owned()));
    state.word_size_bytes = map
        .get("word_size_bytes")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok());
    state.node.os_start_ns = map.get("os_start_ns").and_then(Value::as_u64);
    if let Some(inc) = map.get("exec_incarnation").and_then(Value::as_str) {
        inc.clone_into(&mut state.node.exec_incarnation);
    }
    state.node.node_name = map
        .get("node")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    state.node.os_pid = map
        .get("os_pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    state.node.otp_release = map
        .get("otp_release")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    state.node.erts_version = map
        .get("erts_version")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    state.node.jit_mode = map
        .get("jit_mode")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
}

// A folded frame is also an aggregation key. The friendly display alone
// drops generation tags and the location of a quoted atom boundary.
fn stack_label(raw: &str, app_prefixes: &[&str]) -> String {
    let parsed = parse_beam_symbol(raw, app_prefixes);
    if parsed.is_quoted_atom || parsed.module_version.is_some() {
        parsed.raw
    } else {
        parsed.display
    }
}

fn ingest_process(
    state: &mut IngestState,
    map: &serde_json::Map<String, Value>,
    app_prefixes: &[&str],
) {
    let Some(pid) = map.get("pid").and_then(Value::as_str) else {
        return;
    };
    state.process_records = state.process_records.saturating_add(1);
    let acc = state.procs.entry(pid.to_owned()).or_default();
    acc.sample_count = acc.sample_count.saturating_add(1);
    if acc.registered_name.is_none() {
        acc.registered_name = map
            .get("registered_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    if acc.initial_call.is_none() {
        acc.initial_call = map
            .get("initial_call")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| stack_label(s, app_prefixes));
    }
    let cur_fn = map
        .get("current_function")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| stack_label(s, app_prefixes));
    if cur_fn.is_some() {
        acc.last_function.clone_from(&cur_fn);
    }
    if let Some(status) = map.get("status").and_then(Value::as_str) {
        acc.last_status = Some(status.to_owned());
    }
    let prev_reds = acc.last_reds;
    let reds_delta = if let Some(reds) = map.get("reductions").and_then(Value::as_u64) {
        let first = acc.first_reds.is_none();
        acc.first_reds.get_or_insert(reds);
        let reset = !first && reds < prev_reds;
        if reset {
            acc.first_reds = Some(reds);
            acc.reduction_counter_resets = acc.reduction_counter_resets.saturating_add(1);
        }
        acc.last_reds = reds;
        let delta = if reset {
            0
        } else {
            reds.saturating_sub(if first { reds } else { prev_reds })
        };
        acc.reduction_delta = acc.reduction_delta.saturating_add(delta);
        delta
    } else {
        0
    };
    let mql = map
        .get("message_queue_len")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    acc.peak_mailbox = acc.peak_mailbox.max(mql);
    acc.last_mailbox = mql;
    if let Some(mem) = map.get("memory_bytes").and_then(Value::as_u64) {
        acc.peak_memory = acc.peak_memory.max(mem);
    }

    let proc_label = acc
        .registered_name
        .as_deref()
        .or(acc.initial_call.as_deref())
        .unwrap_or(pid);
    let mut frames = vec![escape_folded_frame(&format!("beam_process:{proc_label}"))];
    if let Some(Value::Array(arr)) = map.get("stack") {
        // current_stacktrace is leaf-first; reverse for root-to-leaf flamegraph convention.
        for item in arr.iter().rev() {
            if let Some(s) = item.as_str() {
                frames.push(escape_folded_frame(&stack_label(s, app_prefixes)));
            }
        }
    } else if let Some(f) = cur_fn {
        frames.push(escape_folded_frame(&f));
    }
    let stack_key = frames.join(";");
    *state.stacks.entry(stack_key).or_insert(0) += 1;
    // Keep process work in a process-only lane; never attribute an interval to
    // the MFA observed at its endpoint. Mailbox depth remains a gauge.
    if reds_delta > 0 {
        let process_stack = escape_folded_frame(&format!("beam_process:{pid}"));
        state.busy_stacks.insert(process_stack, acc.reduction_delta);
    }
}

fn ingest_memory(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
    if !map.get("total").is_some_and(Value::is_u64) {
        return;
    }
    state.memory_records += 1;
    state.samples_observed = state.samples_observed.saturating_add(1);
    let get = |k: &str| map.get(k).and_then(Value::as_u64).unwrap_or(0);
    let total = get("total");
    state.memory.latest_total_bytes = total;
    state.memory.peak_total_bytes = state.memory.peak_total_bytes.max(total);
    state.memory.latest_processes_bytes = map.get("processes").and_then(Value::as_u64);
    state.memory.latest_system_bytes = map.get("system").and_then(Value::as_u64);
    state.memory.latest_atom_bytes = map.get("atom").and_then(Value::as_u64);
    state.memory.latest_binary_bytes = map.get("binary").and_then(Value::as_u64);
    state.memory.latest_code_bytes = map.get("code").and_then(Value::as_u64);
    state.memory.latest_ets_bytes = map.get("ets").and_then(Value::as_u64);
    state.memory.carrier_bytes = map.get("carrier_bytes").and_then(Value::as_u64);
    state.memory.block_bytes = map.get("block_bytes").and_then(Value::as_u64);
    let current = map
        .get("gc_count")
        .and_then(Value::as_u64)
        .zip(map.get("gc_words").and_then(Value::as_u64));
    if let (Some((count, words)), Some((last_count, last_words))) = (current, state.previous_gc) {
        if count < last_count || words < last_words {
            state.memory.gc_counter_resets += 1;
        } else {
            state.memory.gc_intervals += 1;
            state.memory.gc_count_delta = state
                .memory
                .gc_count_delta
                .saturating_add(count - last_count);
            state.memory.gc_words_delta = state
                .memory
                .gc_words_delta
                .saturating_add(words - last_words);
        }
    }
    let gc_advanced = current
        .zip(state.previous_gc)
        .filter(|((count, words), (last_count, last_words))| {
            count >= last_count && words >= last_words
        })
        .map(|((count, _), (last_count, _))| count > last_count);
    ingest_refc_binary_holders(state, map.get("refc_binary_holders"), gc_advanced);
    state.previous_gc = current;
}

fn ingest_refc_binary_holders(
    state: &mut IngestState,
    value: Option<&Value>,
    gc_advanced: Option<bool>,
) {
    let previous_complete = state.previous_holder_coverage.take();
    let Some(snapshot) = value.and_then(|v| RefcBinarySnapshot::deserialize(v).ok()) else {
        return;
    };
    let complete = snapshot.skipped_processes == 0
        && snapshot.truncated_processes == 0
        && snapshot.truncated_entries == 0;
    state.previous_holder_coverage = Some(complete);
    let summary = state.memory.refc_binary_holders.get_or_insert_default();
    summary.snapshots += 1;
    summary.skipped_processes = summary
        .skipped_processes
        .saturating_add(snapshot.skipped_processes);
    summary.truncated_processes = summary
        .truncated_processes
        .saturating_add(snapshot.truncated_processes);
    summary.truncated_entries = summary
        .truncated_entries
        .saturating_add(snapshot.truncated_entries);
    let mut binaries = BTreeMap::<_, BTreeSet<_>>::new();
    for entry in snapshot.entries {
        binaries
            .entry((entry.id, entry.bytes))
            .or_default()
            .insert(entry.pid);
    }
    if let Some(previous_complete) = previous_complete {
        let mut repeated = 0;
        for binary in &summary.latest_binaries {
            if binaries.contains_key(&(binary.id.clone(), binary.bytes)) {
                repeated += 1;
            } else {
                match (complete, gc_advanced) {
                    (true, Some(true)) => summary.no_longer_observed_after_gc += 1,
                    (true, Some(false)) => summary.no_longer_observed_without_gc += 1,
                    _ => summary.no_longer_observed_unknown += 1,
                }
            }
        }
        summary.repeated_candidates += repeated;
        if previous_complete {
            summary.newly_observed_candidates += binaries.len() as u64 - repeated;
        }
    }
    summary.latest_binaries = binaries
        .into_iter()
        .map(|((id, bytes), holders)| BeamRefcBinary { id, bytes, holders })
        .collect();
    summary.latest_unique_bytes = 0;
    summary.latest_holder_reference_bytes = 0;
    for binary in &summary.latest_binaries {
        summary.latest_unique_bytes = summary.latest_unique_bytes.saturating_add(binary.bytes);
        summary.latest_holder_reference_bytes = summary
            .latest_holder_reference_bytes
            .saturating_add(binary.bytes.saturating_mul(binary.holders.len() as u64));
    }
}

fn ingest_binary_holder(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
    let (Some(pid), Some(bytes)) = (
        map.get("pid").and_then(Value::as_str),
        map.get("bytes").and_then(Value::as_u64),
    ) else {
        return;
    };
    state.memory.binary_holders.push(BeamBinaryHolderSummary {
        pid: pid.to_owned(),
        bytes,
        shared_owner_group: map
            .get("shared_owner_group")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    });
}

fn ingest_ets(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
    let Some(name) = map.get("table").and_then(Value::as_str) else {
        return;
    };
    let size = map.get("size").and_then(Value::as_u64).unwrap_or(0);
    let words = map.get("memory_words").and_then(Value::as_u64).unwrap_or(0);
    let entry = state.ets.entry(name.to_owned()).or_insert((0, 0));
    entry.0 = entry.0.max(size);
    entry.1 = entry.1.max(words);
}

fn ingest_msacc(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
    let class = map
        .get("scheduler_class")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let id = map.get("scheduler_id").and_then(Value::as_u64).unwrap_or(0);
    let get = |k: &str| map.get(k).and_then(Value::as_u64).unwrap_or(0);
    let acc = state.scheds.entry(class.to_owned()).or_default();
    acc.ids.insert(id);
    let current = (get("busy"), get("wait"), get("aux"), get("gc"), get("nif"));
    if let Some(previous) = acc.previous_by_id.insert(id, current) {
        let values = [current.0, current.1, current.2, current.3, current.4];
        let old = [previous.0, previous.1, previous.2, previous.3, previous.4];
        let mut delta = [0; 5];
        for i in 0..5 {
            if values[i] < old[i] {
                acc.counter_resets = acc.counter_resets.saturating_add(1);
                return;
            }
            delta[i] = values[i] - old[i];
        }
        acc.measured_intervals += 1;
        acc.deltas.0 = acc.deltas.0.saturating_add(delta[0]);
        acc.deltas.1 = acc.deltas.1.saturating_add(delta[1]);
        acc.deltas.2 = acc.deltas.2.saturating_add(delta[2]);
        acc.deltas.3 = acc.deltas.3.saturating_add(delta[3]);
        acc.deltas.4 = acc.deltas.4.saturating_add(delta[4]);
    }
}

fn rank_processes(procs: BTreeMap<String, ProcAccum>) -> Vec<BeamProcessSummary> {
    let mut processes: Vec<BeamProcessSummary> = procs
        .into_iter()
        .map(|(pid, acc)| BeamProcessSummary {
            pid,
            registered_name: acc.registered_name,
            initial_call: acc.initial_call,
            last_function: acc.last_function,
            last_status: acc.last_status,
            sample_count: acc.sample_count,
            reduction_delta: acc.reduction_delta,
            reduction_counter_resets: acc.reduction_counter_resets,
            peak_mailbox_depth: acc.peak_mailbox,
            last_mailbox_depth: acc.last_mailbox,
            peak_memory_bytes: acc.peak_memory,
        })
        .collect();
    processes.sort_by(|a, b| {
        b.reduction_delta
            .cmp(&a.reduction_delta)
            .then_with(|| b.peak_mailbox_depth.cmp(&a.peak_mailbox_depth))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    processes
}

fn finalize_report(state: IngestState, truncated_tail_dropped: bool) -> BeamReport {
    let processes = rank_processes(state.procs);
    let schedulers = state
        .scheds
        .into_iter()
        .map(|(class, acc)| {
            let (busy, wait, aux, gc, nif) = acc.deltas;
            let scheduler_class = match class.as_str() {
                "normal" => BeamSchedulerClass::Normal,
                "dirty_cpu" => BeamSchedulerClass::DirtyCpu,
                "dirty_io" => BeamSchedulerClass::DirtyIo,
                "aux" => BeamSchedulerClass::Aux,
                "poll" => BeamSchedulerClass::Poll,
                _ => BeamSchedulerClass::Unknown,
            };
            BeamSchedulerSummary {
                scheduler_class,
                scheduler_count: acc.ids.len() as u64,
                busy_ticks: busy,
                wait_ticks: wait,
                aux_ticks: aux,
                gc_ticks: gc,
                nif_ticks: nif,
                counter_resets: acc.counter_resets,
                measured_intervals: acc.measured_intervals,
                accounted_ticks: busy.saturating_add(wait).saturating_add(aux),
            }
        })
        .collect();

    let mut ets_tables: Vec<BeamEtsSummary> = state
        .ets
        .into_iter()
        .map(|(table, (max_size, max_memory_words))| BeamEtsSummary {
            table,
            max_size,
            max_memory_words,
            max_memory_bytes: state
                .word_size_bytes
                .filter(|size| matches!(size, 4 | 8))
                .and_then(|size| max_memory_words.checked_mul(u64::from(size))),
        })
        .collect();
    ets_tables.sort_by(|a, b| {
        b.max_memory_words
            .cmp(&a.max_memory_words)
            .then_with(|| a.table.cmp(&b.table))
    });

    let format_folded = |map: BTreeMap<String, u64>| {
        let mut out = String::new();
        for (stack, weight) in map {
            let _ = writeln!(out, "{stack} {weight}");
        }
        out
    };

    BeamReport {
        schema_version: BEAM_SIDECAR_SCHEMA_VERSION,
        node: state.node,
        platform: state.platform,
        word_size_bytes: state.word_size_bytes,
        exit_status: state.exit_status,
        has_header: state.saw_header,
        has_footer: state.saw_footer,
        memory_records: state.memory_records,
        start_wall_ns: state.start_wall_ns,
        end_wall_ns: state.end_wall_ns,
        identity_gaps: state.identity_gaps,
        samples_observed: state.samples_observed,
        process_records: state.process_records,
        dropped_procs: state.dropped_procs,
        truncated_tail_dropped,
        degraded_unknown_fields: state.unknown_fields.into_iter().collect(),
        first_monotonic_ns: state.first_ns,
        last_monotonic_ns: state.last_ns,
        processes,
        schedulers,
        memory: state.memory,
        ets_tables,
        stacks_folded: format_folded(state.stacks),
        busy_folded: format_folded(state.busy_stacks),
        scheduled_folded: format_folded(state.sched_stacks),
    }
}

/// Writes the standard unified Hot Lap artifact directory (
/// BEAM-specific reduction and sample folded files, `flamegraph.svg`,
/// `summary.txt`, `summary.json`, `capture.json`) from a parsed [`BeamReport`].
///
/// # Errors
/// Returns an error if directory creation, serialization, or flamegraph rendering fails.
pub fn write_beam_artifacts(
    report: &BeamReport,
    out_dir: &Path,
    capture_id: &str,
    started_at_unix_ms: u128,
) -> crate::backends::BackendResult<ArtifactLayout> {
    let layout = ArtifactLayout::new(out_dir.to_path_buf());
    std::fs::create_dir_all(out_dir)?;
    for derived in [
        out_dir.join("stacks.beam.samples.folded"),
        out_dir.join("stacks.beam.reductions.folded"),
        layout.summary_txt(),
        layout.summary_json(),
        layout.capture_json(),
        layout.flamegraph_svg(),
    ] {
        match std::fs::remove_file(derived) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    if !report.stacks_folded.is_empty() {
        std::fs::write(
            out_dir.join("stacks.beam.samples.folded"),
            &report.stacks_folded,
        )?;
    }
    if !report.busy_folded.is_empty() {
        std::fs::write(
            out_dir.join("stacks.beam.reductions.folded"),
            &report.busy_folded,
        )?;
    }
    std::fs::write(layout.summary_txt(), report.text())?;
    let json = serde_json::to_string_pretty(report)?;
    std::fs::write(layout.summary_json(), format!("{json}\n"))?;
    let capture = report.to_capture_record(capture_id, started_at_unix_ms);
    capture.write_to_path(&layout.capture_json())?;

    if !report.stacks_folded.is_empty() {
        let renderer = BuiltinFlamegraphRenderer;
        let title = format!(
            "BEAM Profile ({})",
            report.node.node_name.as_deref().unwrap_or("node")
        );
        let mut lanes = Vec::new();
        if !report.busy_folded.is_empty() {
            lanes.push(FlamegraphLane {
                id: "beam_reductions".to_owned(),
                title: "BEAM Process Reductions".to_owned(),
                scope: "beam_process".to_owned(),
                unit: "reductions".to_owned(),
                count_name: "reductions".to_owned(),
                folded_stacks: report.busy_folded.clone(),
            });
        }
        if !report.stacks_folded.is_empty() {
            lanes.push(FlamegraphLane {
                id: "beam_samples".to_owned(),
                title: "BEAM Observed Stack Samples".to_owned(),
                scope: "beam_process_samples".to_owned(),
                unit: "samples".to_owned(),
                count_name: "samples".to_owned(),
                folded_stacks: report.stacks_folded.clone(),
            });
        }
        if lanes.len() == 1 && lanes[0].id == "beam_samples" {
            let req = FlamegraphRequest {
                title,
                folded_stacks: report.stacks_folded.clone(),
                output: layout.flamegraph_svg(),
            };
            let _ = renderer.render(&req)?;
        } else {
            let req = MultiLaneFlamegraphRequest {
                title,
                subtitle: Some(
                    "Reduction totals and sampled stacks use separate units.".to_owned(),
                ),
                lanes,
                output: layout.flamegraph_svg(),
            };
            let _ = renderer.render_lanes(&req)?;
        }
    }
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::{IngestState, ingest_memory};

    #[test]
    fn holder_disappearance_after_gc_counter_reset_has_unknown_cause() {
        let mut state = IngestState::default();
        let mut observe = |count, entries| {
            let row = serde_json::json!({
                "total": 10_000,
                "gc_count": count,
                "gc_words": count,
                "refc_binary_holders": {
                    "entries": entries,
                    "skipped_processes": 0,
                    "truncated_processes": 0,
                    "truncated_entries": 0
                }
            });
            ingest_memory(&mut state, row.as_object().unwrap());
        };
        observe(
            40,
            serde_json::json!([{"id": "a", "pid": "<0.1.0>", "bytes": 4096}]),
        );
        observe(1, serde_json::json!([]));
        assert_eq!(state.memory.gc_counter_resets, 1);
        let holders = state.memory.refc_binary_holders.unwrap();
        assert_eq!(holders.no_longer_observed_unknown, 1);
        assert_eq!(holders.no_longer_observed_after_gc, 0);
        assert_eq!(holders.no_longer_observed_without_gc, 0);
    }
}
