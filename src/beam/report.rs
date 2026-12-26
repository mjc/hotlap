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
use crate::beam::symbols::{escape_folded_frame, parse_beam_symbol};
use crate::capture::{
    CAPTURE_SCHEMA_VERSION, CaptureRecord, ClockDomain, CollectionMethod, CollectorSource,
    CoverageInfo, CoverageStatus, ExecutionUnit, MeasurementQuantity, MeasurementSeries,
    MeasurementUnit, ProcessLifetime, StackCaptureMode, StackInfo, SymbolizationState, TimeWindow,
    Uncertainty,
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
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamMemorySummary {
    pub latest_total_bytes: u64,
    pub peak_total_bytes: u64,
    pub latest_processes_bytes: u64,
    pub latest_system_bytes: u64,
    pub latest_atom_bytes: u64,
    pub latest_binary_bytes: u64,
    pub latest_code_bytes: u64,
    pub latest_ets_bytes: u64,
    pub gc_count_delta: u64,
    pub gc_words_delta: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamEtsSummary {
    pub table: String,
    pub max_size: u64,
    pub max_memory_words: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeamReport {
    pub schema_version: u32,
    pub node: BeamNodeIdentity,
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
                self.degraded_unknown_fields.join(", ")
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
            let _ = writeln!(
                out,
                "  {} ({label}) reds+={} mailbox_peak={} mailbox_last={} mem_peak={}B status={status} fn={func}",
                proc.pid,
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
                    "  {} (n={}) busy={} wait={} aux={} gc={} nif={}",
                    sched.scheduler_class.as_str(),
                    sched.scheduler_count,
                    sched.busy_ticks,
                    sched.wait_ticks,
                    sched.aux_ticks,
                    sched.gc_ticks,
                    sched.nif_ticks
                );
            }
        }
        let m = &self.memory;
        let _ = writeln!(
            out,
            "\nERTS memory (latest/peak total={}B / {}B; separate from native heap):",
            m.latest_total_bytes, m.peak_total_bytes
        );
        let _ = writeln!(
            out,
            "  processes={}B system={}B atom={}B binary={}B code={}B ets={}B",
            m.latest_processes_bytes,
            m.latest_system_bytes,
            m.latest_atom_bytes,
            m.latest_binary_bytes,
            m.latest_code_bytes,
            m.latest_ets_bytes
        );
        let _ = writeln!(
            out,
            "  GC deltas: count+={} words+={}",
            m.gc_count_delta, m.gc_words_delta
        );
        if !self.ets_tables.is_empty() {
            let _ = writeln!(out, "\nETS tables (bounded snapshot):");
            for t in self.ets_tables.iter().take(10) {
                let _ = writeln!(
                    out,
                    "  {} size_max={} memory_words_max={}",
                    t.table, t.max_size, t.max_memory_words
                );
            }
        }
        out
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
        let coverage_status = if self.dropped_procs > 0 || self.truncated_tail_dropped {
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
            window: TimeWindow::default(),
            clock: ClockDomain::Monotonic {
                source: Some("erlang_monotonic_time".to_owned()),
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
                dropped_records: Some(self.dropped_procs),
                unresolved_frames: Some(0),
                total_value: Some(total_reds),
                notes: Vec::new(),
            },
            raw_refs: Vec::new(),
            observations: Vec::new(),
            beam: Some(meta(BeamMetricKind::Counter)),
        });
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
            window: TimeWindow::default(),
            clock: ClockDomain::Monotonic {
                source: Some("erlang_monotonic_time".to_owned()),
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
                status: CoverageStatus::Complete,
                observed_records: Some(self.samples_observed),
                dropped_records: Some(0),
                unresolved_frames: None,
                total_value: Some(self.memory.latest_total_bytes),
                notes: Vec::new(),
            },
            raw_refs: Vec::new(),
            observations: Vec::new(),
            beam: Some(meta(BeamMetricKind::Gauge)),
        });
        CaptureRecord {
            schema_version: CAPTURE_SCHEMA_VERSION,
            capture_id: capture_id.to_owned(),
            name: self.node.node_name.clone(),
            command: Vec::new(),
            cwd: None,
            platform: std::env::consts::OS.to_owned(),
            started_at_unix_ms,
            ended_at_unix_ms: None,
            exit_status: Some(0),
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
}

#[derive(Default)]
struct SchedAccum {
    ids: BTreeSet<u64>,
    latest_by_id: BTreeMap<u64, (u64, u64, u64, u64, u64)>,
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
    samples_observed: u64,
    process_records: u64,
    dropped_procs: u64,
    first_ns: Option<i128>,
    last_ns: Option<i128>,
    procs: BTreeMap<String, ProcAccum>,
    scheds: BTreeMap<String, SchedAccum>,
    memory: BeamMemorySummary,
    first_gc: Option<(u64, u64)>,
    ets: BTreeMap<String, (u64, u64)>,
    stacks: BTreeMap<String, u64>,
    busy_stacks: BTreeMap<String, u64>,
    sched_stacks: BTreeMap<String, u64>,
    unknown_fields: BTreeSet<String>,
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
        "ets_snapshot" => ingest_ets(state, map),
        "scheduler_msacc" => ingest_msacc(state, map),
        "footer" => {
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

fn ingest_header(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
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
            .map(|s| parse_beam_symbol(s, app_prefixes).display);
    }
    let cur_fn = map
        .get("current_function")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| parse_beam_symbol(s, app_prefixes).display);
    if cur_fn.is_some() {
        acc.last_function.clone_from(&cur_fn);
    }
    if let Some(status) = map.get("status").and_then(Value::as_str) {
        acc.last_status = Some(status.to_owned());
    }
    let prev_reds = acc.last_reds;
    let reds_delta = if let Some(reds) = map.get("reductions").and_then(Value::as_u64) {
        let first = *acc.first_reds.get_or_insert(reds);
        acc.last_reds = reds.max(first);
        reds.saturating_sub(if acc.sample_count == 1 {
            reds
        } else {
            prev_reds
        })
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
                let parsed = parse_beam_symbol(s, app_prefixes);
                frames.push(escape_folded_frame(&parsed.display));
            }
        }
    } else if let Some(f) = cur_fn {
        frames.push(escape_folded_frame(&f));
    }
    let stack_key = frames.join(";");
    *state.stacks.entry(stack_key.clone()).or_insert(0) += 1;
    if reds_delta > 0 {
        *state.busy_stacks.entry(stack_key.clone()).or_insert(0) += reds_delta;
    }
    if mql > 0 {
        *state.sched_stacks.entry(stack_key).or_insert(0) += mql;
    }
}

fn ingest_memory(state: &mut IngestState, map: &serde_json::Map<String, Value>) {
    state.samples_observed = state.samples_observed.saturating_add(1);
    let get = |k: &str| map.get(k).and_then(Value::as_u64).unwrap_or(0);
    let total = get("total");
    state.memory.latest_total_bytes = total;
    state.memory.peak_total_bytes = state.memory.peak_total_bytes.max(total);
    state.memory.latest_processes_bytes = get("processes");
    state.memory.latest_system_bytes = get("system");
    state.memory.latest_atom_bytes = get("atom");
    state.memory.latest_binary_bytes = get("binary");
    state.memory.latest_code_bytes = get("code");
    state.memory.latest_ets_bytes = get("ets");
    let gc_count = get("gc_count");
    let gc_words = get("gc_words");
    let (base_c, base_w) = *state.first_gc.get_or_insert((gc_count, gc_words));
    state.memory.gc_count_delta = gc_count.saturating_sub(base_c);
    state.memory.gc_words_delta = gc_words.saturating_sub(base_w);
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
    acc.latest_by_id.insert(
        id,
        (get("busy"), get("wait"), get("aux"), get("gc"), get("nif")),
    );
}

fn finalize_report(state: IngestState, truncated_tail_dropped: bool) -> BeamReport {
    let mut processes: Vec<BeamProcessSummary> = state
        .procs
        .into_iter()
        .map(|(pid, acc)| BeamProcessSummary {
            pid,
            registered_name: acc.registered_name,
            initial_call: acc.initial_call,
            last_function: acc.last_function,
            last_status: acc.last_status,
            sample_count: acc.sample_count,
            reduction_delta: acc
                .last_reds
                .saturating_sub(acc.first_reds.unwrap_or(acc.last_reds)),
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

    let schedulers = state
        .scheds
        .into_iter()
        .map(|(class, acc)| {
            let (mut busy, mut wait, mut aux, mut gc, mut nif) =
                (0_u64, 0_u64, 0_u64, 0_u64, 0_u64);
            for (b, w, a, g, n) in acc.latest_by_id.values().copied() {
                busy = busy.saturating_add(b);
                wait = wait.saturating_add(w);
                aux = aux.saturating_add(a);
                gc = gc.saturating_add(g);
                nif = nif.saturating_add(n);
            }
            let scheduler_class = match class.as_str() {
                "normal" => BeamSchedulerClass::Normal,
                "dirty_cpu" => BeamSchedulerClass::DirtyCpu,
                "dirty_io" => BeamSchedulerClass::DirtyIo,
                "aux" => BeamSchedulerClass::Aux,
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

/// Writes the standard unified Hot Lap artifact directory (`stacks.folded`,
/// `stacks.tasks.busy.folded`, `stacks.tasks.scheduled.folded`, `flamegraph.svg`,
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
    layout.prepare()?;
    std::fs::write(layout.stacks_folded(), &report.stacks_folded)?;
    if !report.busy_folded.is_empty() {
        std::fs::write(layout.stacks_tasks_busy_folded(), &report.busy_folded)?;
    }
    if !report.scheduled_folded.is_empty() {
        std::fs::write(
            layout.stacks_tasks_scheduled_folded(),
            &report.scheduled_folded,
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
                id: "beam_busy".to_owned(),
                title: "BEAM Processes — Reductions Delta".to_owned(),
                scope: "processes".to_owned(),
                unit: "reductions".to_owned(),
                count_name: "reductions".to_owned(),
                folded_stacks: report.busy_folded.clone(),
            });
        }
        if !report.scheduled_folded.is_empty() {
            lanes.push(FlamegraphLane {
                id: "beam_mailbox".to_owned(),
                title: "BEAM Processes — Mailbox Queue Gauge".to_owned(),
                scope: "mailbox_gauge".to_owned(),
                unit: "messages".to_owned(),
                count_name: "messages".to_owned(),
                folded_stacks: report.scheduled_folded.clone(),
            });
        }
        if lanes.is_empty() {
            let req = FlamegraphRequest {
                title,
                folded_stacks: report.stacks_folded.clone(),
                output: layout.flamegraph_svg(),
            };
            let _ = renderer.render(&req)?;
        } else {
            lanes.push(FlamegraphLane {
                id: "beam_samples".to_owned(),
                title: "BEAM Processes — Observed Stack Samples".to_owned(),
                scope: "process_samples".to_owned(),
                unit: "samples".to_owned(),
                count_name: "samples".to_owned(),
                folded_stacks: report.stacks_folded.clone(),
            });
            let req = MultiLaneFlamegraphRequest {
                title,
                subtitle: Some(
                    "Independent lanes with separate units; do not sum reductions with mailbox gauges or samples."
                        .to_owned(),
                ),
                lanes,
                output: layout.flamegraph_svg(),
            };
            let _ = renderer.render_lanes(&req)?;
        }
    }
    Ok(layout)
}
