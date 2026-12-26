//! Scoped lab-only parsers for OTP `tprof` exports, isolated `lcnt` lock contention reports,
//! collector-clarity metadata, wake-to-run delay accounting, and bounded scheduling/request-span
//! correlation without inventing causality.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{BufReader, Read};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::beam::capture::{SidecarReadError, read_bounded_line};
use crate::beam::symbols::{ParsedBeamSymbol, parse_beam_symbol};

pub const MAX_DIAG_LINE_BYTES: usize = 64 * 1024;
pub const MAX_DIAG_RECORDS: usize = 200_000;
pub const MAX_DIAG_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_CORRELATION_SPANS: usize = 100_000;
pub const MAX_CORRELATION_OBSERVATIONS: usize = 200_000;

/// Distinguishes what a native or BEAM collector actually observed so summaries
/// never conflate OS waits, syscall durations, or sampled scheduler snapshots
/// with exact BEAM queued-process wake-to-run delay.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectorDataBasis {
    OsThreadWaits,
    OsThreadWaitsAndSchedDelay,
    SyscallDurations,
    SampledSchedulerState,
}

impl CollectorDataBasis {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OsThreadWaits => "os_thread_waits",
            Self::OsThreadWaitsAndSchedDelay => "os_thread_waits_and_sched_delay",
            Self::SyscallDurations => "syscall_durations",
            Self::SampledSchedulerState => "sampled_scheduler_state",
        }
    }
}

/// Concise collector availability and scope metadata emitted by off-CPU,
/// latency, and async backends when no authorized BEAM exporter is attached.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CollectorAvailabilitySummary {
    pub available_collectors: Vec<String>,
    pub data_basis: CollectorDataBasis,
    pub data_basis_detail: String,
    pub idle_excluded_from_blocked: bool,
    pub beam_lane_status: &'static str,
    pub beam_lane_missing_reason: String,
    pub wake_to_run_claim: &'static str,
    pub diagnostic_note: String,
}

impl CollectorAvailabilitySummary {
    #[must_use]
    pub fn perf_sched() -> Self {
        let missing = "no authorized local BEAM exporter attached; logical BEAM process and scheduler lanes are unavailable";
        let detail = "OS thread off-CPU waits and kernel scheduler delays (perf sched timehist)";
        let wake_claim = "unmeasured_for_beam_processes: requires matched BEAM wakeup->run events; OS thread waits and kernel sched_delay do not measure queued BEAM process wake-to-run delay";
        Self {
            available_collectors: vec!["perf_sched".to_owned()],
            data_basis: CollectorDataBasis::OsThreadWaitsAndSchedDelay,
            data_basis_detail: detail.to_owned(),
            idle_excluded_from_blocked: false,
            beam_lane_status: "unavailable",
            beam_lane_missing_reason: missing.to_owned(),
            wake_to_run_claim: wake_claim,
            diagnostic_note: format!(
                "collector clarity: available=[perf_sched]; data=os_thread_waits_and_sched_delay ({detail}); beam_lane=unavailable ({missing}); beam_wake_to_run=unmeasured (requires matched wakeup->run events)"
            ),
        }
    }

    #[must_use]
    pub fn bpftrace_offcpu() -> Self {
        let missing = "no authorized local BEAM exporter attached; logical BEAM process and scheduler lanes are unavailable";
        let detail = "OS thread off-CPU wait stacks (bpftrace sched_switch, prev_state != 0)";
        let wake_claim = "unmeasured_for_beam_processes: requires matched BEAM wakeup->run events; OS thread off-CPU waits do not measure queued BEAM process wake-to-run delay";
        Self {
            available_collectors: vec!["bpftrace".to_owned()],
            data_basis: CollectorDataBasis::OsThreadWaits,
            data_basis_detail: detail.to_owned(),
            idle_excluded_from_blocked: false,
            beam_lane_status: "unavailable",
            beam_lane_missing_reason: missing.to_owned(),
            wake_to_run_claim: wake_claim,
            diagnostic_note: format!(
                "collector clarity: available=[bpftrace]; data=os_thread_waits ({detail}); beam_lane=unavailable ({missing}); beam_wake_to_run=unmeasured (requires matched wakeup->run events)"
            ),
        }
    }

    #[must_use]
    pub fn strace_syscalls() -> Self {
        let missing = "no authorized local BEAM exporter attached; logical BEAM process and mailbox lanes are unavailable";
        let detail = "OS syscall counts and cumulative durations (strace -f -ttt -T)";
        let wake_claim = "unmeasured_for_beam_processes: syscall durations do not measure BEAM mailbox latency or queued-process wake-to-run delay";
        Self {
            available_collectors: vec!["strace".to_owned()],
            data_basis: CollectorDataBasis::SyscallDurations,
            data_basis_detail: detail.to_owned(),
            idle_excluded_from_blocked: false,
            beam_lane_status: "unavailable",
            beam_lane_missing_reason: missing.to_owned(),
            wake_to_run_claim: wake_claim,
            diagnostic_note: format!(
                "collector clarity: available=[strace]; data=syscall_durations ({detail}); beam_lane=unavailable ({missing}); beam_wake_to_run=unmeasured (syscall durations are not queued-process wake-to-run delay)"
            ),
        }
    }

    #[must_use]
    pub fn macos_xctrace_thread_state() -> Self {
        let missing = "no authorized local BEAM exporter attached; logical BEAM process and scheduler lanes are unavailable";
        let detail = "OS thread state intervals (Blocked/Runnable/Preempted/Running; Idle excluded from blocked waits) and context-switch samples";
        let wake_claim = "unmeasured_for_beam_processes: requires matched BEAM wakeup->run events; OS thread Blocked/Runnable intervals and Idle exclusions do not measure queued BEAM process wake-to-run delay";
        Self {
            available_collectors: vec!["macos_xctrace (System Trace)".to_owned()],
            data_basis: CollectorDataBasis::OsThreadWaits,
            data_basis_detail: detail.to_owned(),
            idle_excluded_from_blocked: true,
            beam_lane_status: "unavailable",
            beam_lane_missing_reason: missing.to_owned(),
            wake_to_run_claim: wake_claim,
            diagnostic_note: format!(
                "collector clarity: available=[macos_xctrace (System Trace)]; data=os_thread_waits ({detail}); beam_lane=unavailable ({missing}); beam_wake_to_run=unmeasured (requires matched wakeup->run events)"
            ),
        }
    }

    #[must_use]
    pub fn macos_xctrace_syscalls() -> Self {
        let missing = "no authorized local BEAM exporter attached; logical BEAM process and mailbox lanes are unavailable";
        let detail = "OS syscall counts and cumulative durations (System Trace syscall table)";
        let wake_claim = "unmeasured_for_beam_processes: syscall durations do not measure BEAM mailbox latency or queued-process wake-to-run delay";
        Self {
            available_collectors: vec!["macos_xctrace (System Trace)".to_owned()],
            data_basis: CollectorDataBasis::SyscallDurations,
            data_basis_detail: detail.to_owned(),
            idle_excluded_from_blocked: false,
            beam_lane_status: "unavailable",
            beam_lane_missing_reason: missing.to_owned(),
            wake_to_run_claim: wake_claim,
            diagnostic_note: format!(
                "collector clarity: available=[macos_xctrace (System Trace)]; data=syscall_durations ({detail}); beam_lane=unavailable ({missing}); beam_wake_to_run=unmeasured (syscall durations are not queued-process wake-to-run delay)"
            ),
        }
    }

    #[must_use]
    pub fn sampled_beam_scheduler(collector: &str) -> Self {
        let detail = "point-in-time sampled BEAM scheduler and process state snapshots";
        let wake_claim = "unmeasured_from_samples: sampled scheduler state distinguishes Idle vs runnable snapshots but cannot claim wake-to-run duration or tail latencies without matched wakeup->run events";
        Self {
            available_collectors: vec![collector.to_owned()],
            data_basis: CollectorDataBasis::SampledSchedulerState,
            data_basis_detail: detail.to_owned(),
            idle_excluded_from_blocked: true,
            beam_lane_status: "sampled_only",
            beam_lane_missing_reason:
                "no matched BEAM wakeup->run event stream; only sampled scheduler snapshots are available"
                    .to_owned(),
            wake_to_run_claim: wake_claim,
            diagnostic_note: format!(
                "collector clarity: available=[{collector}]; data=sampled_scheduler_state ({detail}); beam_wake_to_run=unmeasured (requires matched wakeup->run events)"
            ),
        }
    }
}

/// Strictly separates idle time, blocked OS threads, sampled queued BEAM
/// processes, and measured wake-to-run delays.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulingObservationKind {
    /// OS thread or BEAM scheduler idle with no pending work.
    Idle,
    /// OS thread blocked in kernel/syscall/synchronization wait.
    BlockedOsThread,
    /// Point-in-time observation of a runnable/queued BEAM process (no duration claim).
    QueuedBeamProcess,
    /// Exact elapsed delay measured strictly from a matched wakeup->run event pair.
    MeasuredWakeToRunDelay,
}

impl SchedulingObservationKind {
    /// Returns `true` only when this observation kind can validly back wake-to-run
    /// duration or tail-latency statistics.
    #[must_use]
    pub const fn supports_wake_to_run_latency(self) -> bool {
        matches!(self, Self::MeasuredWakeToRunDelay)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeRunEventKind {
    Wakeup,
    Run,
}

/// Monotonic scheduling transition event for a single BEAM process.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WakeRunEvent {
    pub node: String,
    pub vm_incarnation: String,
    pub clock_domain: String,
    pub pid: String,
    pub monotonic_ns: i64,
    pub kind: WakeRunEventKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WakeToRunSummary {
    pub observation_kind: SchedulingObservationKind,
    pub matched_pairs: usize,
    pub unmatched_wakeups: usize,
    pub unmatched_runs: usize,
    pub ambiguous_events: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ns: Option<u64>,
    pub claim_note: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WakeToRunError {
    TooManyEvents { found: usize, limit: usize },
    InvalidEvent { detail: &'static str },
    IncompatibleClockDomain { clock_domain: String },
}

impl fmt::Display for WakeToRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyEvents { found, limit } => {
                write!(f, "too many wake/run events: {found} exceeds limit {limit}")
            }
            Self::InvalidEvent { detail } => write!(f, "invalid wake/run event: {detail}"),
            Self::IncompatibleClockDomain { clock_domain } => {
                write!(
                    f,
                    "wake/run events require a comparable monotonic clock domain, got '{clock_domain}'"
                )
            }
        }
    }
}

impl std::error::Error for WakeToRunError {}

/// Measures wake-to-run scheduling delays strictly from matched `Wakeup -> Run`
/// event pairs belonging to the same `(node, vm_incarnation, clock_domain, pid)`.
///
/// Unmatched wakeups, unmatched runs, and overlapping/ambiguous back-to-back
/// wakeups are counted explicitly and never fabricated into durations. When no
/// matched pairs exist, all duration and tail-latency fields remain `None`.
///
/// # Errors
/// Returns [`WakeToRunError`] when the event slice exceeds [`MAX_CORRELATION_OBSERVATIONS`],
/// any event lacks required identity fields, or uses a non-monotonic/unknown clock domain.
pub fn measure_wake_to_run_delays(
    events: &[WakeRunEvent],
) -> Result<WakeToRunSummary, WakeToRunError> {
    if events.len() > MAX_CORRELATION_OBSERVATIONS {
        return Err(WakeToRunError::TooManyEvents {
            found: events.len(),
            limit: MAX_CORRELATION_OBSERVATIONS,
        });
    }
    let mut by_key =
        BTreeMap::<(&str, &str, &str, &str), Vec<(i64, usize, WakeRunEventKind)>>::new();
    for (idx, event) in events.iter().enumerate() {
        if event.node.trim().is_empty()
            || event.vm_incarnation.trim().is_empty()
            || event.pid.trim().is_empty()
        {
            return Err(WakeToRunError::InvalidEvent {
                detail: "node, vm_incarnation, and pid must be non-empty",
            });
        }
        if !is_comparable_monotonic_clock_domain(&event.clock_domain) {
            return Err(WakeToRunError::IncompatibleClockDomain {
                clock_domain: event.clock_domain.clone(),
            });
        }
        let key = (
            event.node.as_str(),
            event.vm_incarnation.as_str(),
            event.clock_domain.as_str(),
            event.pid.as_str(),
        );
        by_key
            .entry(key)
            .or_default()
            .push((event.monotonic_ns, idx, event.kind));
    }

    let mut delays = Vec::new();
    let mut unmatched_wakeups = 0_usize;
    let mut unmatched_runs = 0_usize;
    let mut ambiguous_events = 0_usize;

    for mut timeline in by_key.into_values() {
        pair_timeline_events(
            &mut timeline,
            &mut delays,
            &mut unmatched_wakeups,
            &mut unmatched_runs,
            &mut ambiguous_events,
        );
    }

    Ok(summarize_wake_to_run(
        delays,
        unmatched_wakeups,
        unmatched_runs,
        ambiguous_events,
    ))
}

fn pair_timeline_events(
    timeline: &mut [(i64, usize, WakeRunEventKind)],
    delays: &mut Vec<u64>,
    unmatched_wakeups: &mut usize,
    unmatched_runs: &mut usize,
    ambiguous_events: &mut usize,
) {
    // Sort by timestamp, placing Wakeup before Run when timestamps are equal
    // so zero-delay same-tick wakeup->run pairs stay ordered while preserving input order.
    timeline.sort_by_key(|&(ts, idx, kind)| {
        let order = match kind {
            WakeRunEventKind::Wakeup => 0_u8,
            WakeRunEventKind::Run => 1_u8,
        };
        (ts, order, idx)
    });
    let mut pending_wakeup: Option<i64> = None;
    let mut ambiguous_pending = false;
    for &(ts, _, kind) in timeline.iter() {
        match kind {
            WakeRunEventKind::Wakeup => {
                if pending_wakeup.is_some() || ambiguous_pending {
                    if pending_wakeup.take().is_some() {
                        *ambiguous_events += 1;
                    }
                    *ambiguous_events += 1;
                    ambiguous_pending = true;
                } else {
                    pending_wakeup = Some(ts);
                }
            }
            WakeRunEventKind::Run => {
                if ambiguous_pending {
                    *ambiguous_events += 1;
                    ambiguous_pending = false;
                } else if let Some(wake_ts) = pending_wakeup.take() {
                    if let Some(delta) = ts
                        .checked_sub(wake_ts)
                        .and_then(|diff| u64::try_from(diff).ok())
                    {
                        delays.push(delta);
                    } else {
                        *ambiguous_events += 1;
                    }
                } else {
                    *unmatched_runs += 1;
                }
            }
        }
    }
    if pending_wakeup.is_some() {
        *unmatched_wakeups += 1;
    }
}

fn summarize_wake_to_run(
    mut delays: Vec<u64>,
    unmatched_wakeups: usize,
    unmatched_runs: usize,
    ambiguous_events: usize,
) -> WakeToRunSummary {
    if delays.is_empty() {
        return WakeToRunSummary {
            observation_kind: SchedulingObservationKind::QueuedBeamProcess,
            matched_pairs: 0,
            unmatched_wakeups,
            unmatched_runs,
            ambiguous_events,
            min_ns: None,
            p50_ns: None,
            p95_ns: None,
            p99_ns: None,
            max_ns: None,
            claim_note: "no matched wakeup->run event pairs; wake-to-run duration and tail latencies are unavailable",
        };
    }

    delays.sort_unstable();
    let matched_pairs = delays.len();
    WakeToRunSummary {
        observation_kind: SchedulingObservationKind::MeasuredWakeToRunDelay,
        matched_pairs,
        unmatched_wakeups,
        unmatched_runs,
        ambiguous_events,
        min_ns: Some(delays[0]),
        p50_ns: Some(nearest_rank_percentile(&delays, 50)),
        p95_ns: Some(nearest_rank_percentile(&delays, 95)),
        p99_ns: Some(nearest_rank_percentile(&delays, 99)),
        max_ns: Some(delays[matched_pairs - 1]),
        claim_note: "measured strictly from matched monotonic wakeup->run event pairs on identical node/incarnation/clock/pid",
    }
}

fn nearest_rank_percentile(sorted: &[u64], percentile: usize) -> u64 {
    let n = sorted.len();
    let rank = (n * percentile).div_ceil(100);
    sorted[rank.saturating_sub(1).min(n - 1)]
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TprofMode {
    CallTime,
    CallCount,
    CallMemory,
}

impl TprofMode {
    #[must_use]
    pub const fn unit_str(self) -> &'static str {
        match self {
            Self::CallTime => "microseconds",
            Self::CallCount => "count",
            Self::CallMemory => "words",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TprofEntry {
    pub symbol: ParsedBeamSymbol,
    pub calls: u64,
    pub measurement: u64,
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TprofImportReport {
    pub mode: TprofMode,
    pub unit: String,
    pub lab_scope: bool,
    pub entries: Vec<TprofEntry>,
    pub skipped_lines: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loss_markers: Vec<String>,
    pub lab_only_note: &'static str,
}

/// Parses bounded OTP `tprof` exports, supporting both normalized rows
/// (`<mod>:<fun>/<arity> <calls> <value>`) and real OTP 29 `tprof:format/1,2`
/// tables (`call_time`, `call_count`, and `call_memory`), while preserving
/// quoted atoms, units, loss markers, and explicit lab scope.
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, line-length, record-count, byte-size,
/// or conflicting table-header unit errors.
#[allow(clippy::too_many_lines)]
pub fn parse_tprof_reader<R: Read>(
    reader: R,
    mode: TprofMode,
    app_prefixes: &[&str],
) -> Result<TprofImportReport, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut entries = Vec::new();
    let mut loss_markers = Vec::new();
    let mut skipped_lines = 0_usize;
    let mut line_no = 0_usize;
    let mut bytes_read = 0_u64;
    let mut current_process: Option<String> = None;
    let unit = mode.unit_str().to_owned();

    loop {
        line_buf.clear();
        let n = read_bounded_line(&mut buf, &mut line_buf, MAX_DIAG_LINE_BYTES, line_no + 1)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        bytes_read = bytes_read
            .checked_add(n as u64)
            .ok_or(SidecarReadError::TooManyBytes {
                limit: MAX_DIAG_BYTES,
            })?;
        if bytes_read > MAX_DIAG_BYTES {
            return Err(SidecarReadError::TooManyBytes {
                limit: MAX_DIAG_BYTES,
            });
        }
        let Ok(raw) = std::str::from_utf8(&line_buf) else {
            skipped_lines += 1;
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(loss) = detect_loss_marker(trimmed) {
            loss_markers.push(loss);
            continue;
        }
        if trimmed.starts_with('#') || trimmed == "Trace is empty" {
            continue;
        }
        if let Some(proc_label) = parse_tprof_process_header(trimmed) {
            current_process = Some(proc_label);
            continue;
        }
        if let Some(header_mode) = parse_tprof_table_header(trimmed) {
            if header_mode != mode {
                return Err(SidecarReadError::Io(format!(
                    "tprof table header on line {line_no} declares {header_mode:?} ({}) which conflicts with requested mode {mode:?} ({})",
                    header_mode.unit_str(),
                    mode.unit_str()
                )));
            }
            continue;
        }
        if is_tprof_total_footer(trimmed) {
            continue;
        }
        let Some((mfa, calls, measurement)) = parse_tprof_data_line(trimmed, mode) else {
            skipped_lines += 1;
            continue;
        };
        if entries.len() >= MAX_DIAG_RECORDS {
            return Err(SidecarReadError::TooManyRecords {
                limit: MAX_DIAG_RECORDS,
            });
        }
        entries.push(TprofEntry {
            symbol: parse_beam_symbol(mfa, app_prefixes),
            calls,
            measurement,
            unit: unit.clone(),
            process: current_process.clone(),
        });
    }
    entries.sort_by(|a, b| {
        b.measurement
            .cmp(&a.measurement)
            .then_with(|| b.calls.cmp(&a.calls))
            .then_with(|| a.symbol.group_key.cmp(&b.symbol.group_key))
    });
    Ok(TprofImportReport {
        mode,
        unit,
        lab_scope: true,
        entries,
        skipped_lines,
        loss_markers,
        lab_only_note: "OTP tprof uses call tracing; treat results as lab-only and do not sum with sampled CPU weights.",
    })
}

fn parse_tprof_process_header(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("****** Process ")?;
    let (proc_id, _) = rest.split_once("--")?;
    let proc_id = proc_id.trim();
    (!proc_id.is_empty()).then(|| proc_id.to_owned())
}

fn parse_tprof_table_header(trimmed: &str) -> Option<TprofMode> {
    if !trimmed.starts_with("FUNCTION") || !trimmed.contains("CALLS") || !trimmed.contains('%') {
        return None;
    }
    if trimmed.contains("TIME (us)") {
        Some(TprofMode::CallTime)
    } else if trimmed.contains("WORDS") {
        Some(TprofMode::CallMemory)
    } else if !trimmed.contains("PER CALL") {
        Some(TprofMode::CallCount)
    } else {
        None
    }
}

fn is_tprof_total_footer(trimmed: &str) -> bool {
    let Some(before_pct) = strip_trailing_bracket_percent(trimmed) else {
        return false;
    };
    let rest = before_pct.trim();
    rest.is_empty() || rest.parse::<u64>().is_ok()
}

fn strip_trailing_bracket_percent(trimmed: &str) -> Option<&str> {
    let inner = trimmed.strip_suffix(']')?;
    let (head, pct_str) = inner.rsplit_once('[')?;
    let pct = pct_str.trim().parse::<f64>().ok()?;
    if !pct.is_finite() {
        return None;
    }
    Some(head.trim_end())
}

fn parse_tprof_data_line(trimmed: &str, mode: TprofMode) -> Option<(&str, u64, u64)> {
    if let Some(before_pct) = strip_trailing_bracket_percent(trimmed) {
        return match mode {
            TprofMode::CallCount => {
                let (mfa_raw, calls_s) = before_pct.rsplit_once(char::is_whitespace)?;
                let mfa = mfa_raw.trim_end();
                if mfa.is_empty() {
                    return None;
                }
                let calls = calls_s.parse::<u64>().ok()?;
                Some((mfa, calls, calls))
            }
            TprofMode::CallTime | TprofMode::CallMemory => {
                // Real OTP 29 call_time / call_memory row:
                // `<mfa> <calls> <measurement> <per_call_float> [<percent>]`
                let (before_per_call, per_call_s) = before_pct.rsplit_once(char::is_whitespace)?;
                let per_call = per_call_s.parse::<f64>().ok()?;
                if !per_call.is_finite() || per_call < 0.0 {
                    return None;
                }
                parse_two_trailing_u64(before_per_call.trim_end())
            }
        };
    }

    // Normalized format: `<mfa> <calls> <measurement>` (and `<mfa> <calls>` for CallCount).
    if let Some(parsed) = parse_two_trailing_u64(trimmed) {
        return Some(parsed);
    }
    if mode == TprofMode::CallCount {
        let (mfa_raw, calls_s) = trimmed.rsplit_once(char::is_whitespace)?;
        let mfa = mfa_raw.trim_end();
        if !mfa.is_empty()
            && let Ok(calls) = calls_s.parse::<u64>()
        {
            return Some((mfa, calls, calls));
        }
    }
    None
}

fn parse_two_trailing_u64(input: &str) -> Option<(&str, u64, u64)> {
    // Parse the two trailing numeric columns from the right so quoted MFAs
    // containing whitespace (for example `'my mod':'my fun'/1 10 500`) stay intact.
    let (head, val_s) = input.rsplit_once(char::is_whitespace)?;
    let (mfa_raw, calls_s) = head.trim_end().rsplit_once(char::is_whitespace)?;
    let mfa = mfa_raw.trim_end();
    if mfa.is_empty() {
        return None;
    }
    let calls = calls_s.parse::<u64>().ok()?;
    let measurement = val_s.parse::<u64>().ok()?;
    Some((mfa, calls, measurement))
}

fn detect_loss_marker(trimmed: &str) -> Option<String> {
    let lower = trimmed.to_ascii_lowercase();
    let is_tprof_warning = lower.contains("tprof encountered an error tracing module")
        || lower.contains("reloaded or untraced");
    let is_explicit_loss = trimmed.starts_with('#')
        && (lower.contains("loss")
            || lower.contains("dropped")
            || lower.contains("truncated")
            || lower.contains("lock_counting: false")
            || lower.contains("lock counting disabled"));
    if is_tprof_warning || is_explicit_loss {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LcntLockEntry {
    pub lock: String,
    pub tries: u64,
    pub collisions: u64,
    pub collision_ratio: f64,
    pub wait_time_us: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LcntImportReport {
    pub unit: &'static str,
    pub lab_scope: bool,
    pub locks: Vec<LcntLockEntry>,
    pub skipped_lines: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loss_markers: Vec<String>,
    pub lab_only_note: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct LcntTableLayout {
    lock_col: usize,
    tries_col: usize,
    colls_col: usize,
    time_col: usize,
    min_cols: usize,
}

/// Parses bounded OTP `lcnt` reports, supporting both normalized 4-column rows
/// (`<lock> <tries> <collisions> <wait_us>`) and real OTP 29 `lcnt:conflicts/0,1`
/// formatted tables (with optional `id`, `type`, `location`, `collisions [%]`,
/// `duration [%]`, and `histogram [log2(us)]` columns).
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, line-length, record-count, or byte-size limits.
#[allow(clippy::too_many_lines)]
pub fn parse_lcnt_reader<R: Read>(reader: R) -> Result<LcntImportReport, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut locks = Vec::new();
    let mut loss_markers = Vec::new();
    let mut skipped_lines = 0_usize;
    let mut line_no = 0_usize;
    let mut bytes_read = 0_u64;
    let mut table_layout: Option<LcntTableLayout> = None;

    loop {
        line_buf.clear();
        let n = read_bounded_line(&mut buf, &mut line_buf, MAX_DIAG_LINE_BYTES, line_no + 1)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        bytes_read = bytes_read
            .checked_add(n as u64)
            .ok_or(SidecarReadError::TooManyBytes {
                limit: MAX_DIAG_BYTES,
            })?;
        if bytes_read > MAX_DIAG_BYTES {
            return Err(SidecarReadError::TooManyBytes {
                limit: MAX_DIAG_BYTES,
            });
        }
        let Ok(raw) = std::str::from_utf8(&line_buf) else {
            skipped_lines += 1;
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(loss) = detect_loss_marker(trimmed) {
            loss_markers.push(loss);
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }
        if let Some(layout) = parse_lcnt_table_header(trimmed) {
            table_layout = Some(layout);
            continue;
        }
        if table_layout.is_some() && is_lcnt_divider(trimmed) {
            continue;
        }
        let parsed = if let Some(layout) = table_layout {
            parse_lcnt_table_row(trimmed, layout)
        } else {
            parse_lcnt_normalized_row(trimmed)
        };
        let Some((lock, tries, collisions, wait_time_us)) = parsed else {
            skipped_lines += 1;
            continue;
        };
        if collisions > tries {
            skipped_lines += 1;
            continue;
        }
        if locks.len() >= MAX_DIAG_RECORDS {
            return Err(SidecarReadError::TooManyRecords {
                limit: MAX_DIAG_RECORDS,
            });
        }
        #[allow(clippy::cast_precision_loss)]
        let collision_ratio = if tries == 0 {
            0.0
        } else {
            collisions as f64 / tries as f64
        };
        locks.push(LcntLockEntry {
            lock: lock.to_owned(),
            tries,
            collisions,
            collision_ratio,
            wait_time_us,
        });
    }
    locks.sort_by(|a, b| {
        b.wait_time_us
            .cmp(&a.wait_time_us)
            .then_with(|| b.collisions.cmp(&a.collisions))
            .then_with(|| a.lock.cmp(&b.lock))
    });
    Ok(LcntImportReport {
        unit: "microseconds",
        lab_scope: true,
        locks,
        skipped_lines,
        loss_markers,
        lab_only_note: "lcnt lock contention comes from isolated ERTS lock instrumentation; do not combine with OS futex waits.",
    })
}

fn parse_lcnt_table_header(trimmed: &str) -> Option<LcntTableLayout> {
    if !trimmed.contains("#tries") || !trimmed.contains("#collisions") {
        return None;
    }
    // OTP lcnt headers use multi-word labels: "collisions [%]", "time [us]",
    // "duration [%]", "histogram [log2(us)]". Normalize them to single column tokens.
    let normalized = trimmed
        .replace("collisions [%]", "collisions_pct")
        .replace("time [us]", "time_us")
        .replace("duration [%]", "duration_pct")
        .replace("histogram [log2(us)]", "histogram");
    let cols: Vec<&str> = normalized.split_whitespace().collect();
    let lock_col = cols.iter().position(|&c| c == "lock" || c == "location")?;
    let tries_col = cols.iter().position(|&c| c == "#tries")?;
    let colls_col = cols.iter().position(|&c| c == "#collisions")?;
    let time_col = cols.iter().position(|&c| c == "time_us")?;
    let min_cols = [lock_col, tries_col, colls_col, time_col]
        .into_iter()
        .max()?
        + 1;
    Some(LcntTableLayout {
        lock_col,
        tries_col,
        colls_col,
        time_col,
        min_cols,
    })
}

fn is_lcnt_divider(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.contains('-')
        && trimmed.chars().all(|c| c == '-' || c.is_whitespace())
}

fn parse_lcnt_table_row(trimmed: &str, layout: LcntTableLayout) -> Option<(&str, u64, u64, u64)> {
    // Strip optional trailing histogram `| ... |` before splitting columns.
    let without_hist = trimmed
        .split_once('|')
        .map_or(trimmed, |(before, _)| before.trim_end());
    let cols: Vec<&str> = without_hist.split_whitespace().collect();
    if cols.len() < layout.min_cols {
        return None;
    }
    let lock = cols[layout.lock_col];
    let tries = cols[layout.tries_col].parse::<u64>().ok()?;
    let collisions = cols[layout.colls_col].parse::<u64>().ok()?;
    let wait_time_us = cols[layout.time_col].parse::<u64>().ok()?;
    Some((lock, tries, collisions, wait_time_us))
}

fn parse_lcnt_normalized_row(trimmed: &str) -> Option<(&str, u64, u64, u64)> {
    let mut parts = trimmed.split_whitespace();
    let (Some(lock), Some(tries_s), Some(col_s), Some(wait_s)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if parts.next().is_some() {
        return None;
    }
    let (Ok(tries), Ok(collisions), Ok(wait_time_us)) = (
        tries_s.parse::<u64>(),
        col_s.parse::<u64>(),
        wait_s.parse::<u64>(),
    ) else {
        return None;
    };
    Some((lock, tries, collisions, wait_time_us))
}

/// Preexisting monotonic request span correlated against BEAM process snapshots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RequestSpan {
    pub span_id: String,
    pub node: String,
    pub vm_incarnation: String,
    pub clock_domain: String,
    pub pid: String,
    pub start_ns: i64,
    pub end_ns: i64,
}

impl RequestSpan {
    /// Constructs a validated [`RequestSpan`], rejecting missing start/end
    /// endpoints, empty identity fields, non-monotonic clock domains, and
    /// empty or inverted intervals.
    ///
    /// # Errors
    /// Returns [`CorrelationError::MissingEndpoint`], [`CorrelationError::IncompatibleClockDomain`],
    /// or [`CorrelationError::InvalidSpan`].
    pub fn try_new(
        span_id: String,
        node: String,
        vm_incarnation: String,
        clock_domain: String,
        pid: String,
        start_ns: Option<i64>,
        end_ns: Option<i64>,
    ) -> Result<Self, CorrelationError> {
        let (Some(start_ns), Some(end_ns)) = (start_ns, end_ns) else {
            return Err(CorrelationError::MissingEndpoint { span_id });
        };
        if !is_comparable_monotonic_clock_domain(&clock_domain) {
            return Err(CorrelationError::IncompatibleClockDomain { clock_domain });
        }
        if span_id.trim().is_empty()
            || node.trim().is_empty()
            || vm_incarnation.trim().is_empty()
            || pid.trim().is_empty()
            || start_ns >= end_ns
        {
            return Err(CorrelationError::InvalidSpan { span_id });
        }
        Ok(Self {
            span_id,
            node,
            vm_incarnation,
            clock_domain,
            pid,
            start_ns,
            end_ns,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessObservation {
    pub node: String,
    pub vm_incarnation: String,
    pub clock_domain: String,
    pub pid: String,
    pub monotonic_ns: i64,
    pub mailbox_depth: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SpanCorrelation {
    pub span_id: String,
    pub pid: String,
    pub overlapping_observations: usize,
    pub peak_mailbox_depth: Option<u64>,
    pub causal_claim: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CorrelationError {
    TooManySpans {
        found: usize,
        limit: usize,
    },
    TooManyObservations {
        found: usize,
        limit: usize,
    },
    InvalidSpan {
        span_id: String,
    },
    InvalidObservation {
        detail: &'static str,
    },
    MissingEndpoint {
        span_id: String,
    },
    IncompatibleClockDomain {
        clock_domain: String,
    },
    DuplicateSpanId {
        span_id: String,
    },
    OverlappingSpans {
        first_span_id: String,
        second_span_id: String,
        pid: String,
    },
    TooManyOverlaps,
}

impl fmt::Display for CorrelationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManySpans { found, limit } => {
                write!(f, "too many request spans: {found} exceeds limit {limit}")
            }
            Self::TooManyObservations { found, limit } => {
                write!(
                    f,
                    "too many process observations: {found} exceeds limit {limit}"
                )
            }
            Self::InvalidSpan { span_id } => write!(f, "invalid request span '{span_id}'"),
            Self::InvalidObservation { detail } => {
                write!(f, "invalid process observation: {detail}")
            }
            Self::MissingEndpoint { span_id } => {
                write!(
                    f,
                    "request span '{span_id}' is missing start or end timestamp"
                )
            }
            Self::IncompatibleClockDomain { clock_domain } => {
                write!(
                    f,
                    "request span correlation requires a comparable monotonic clock domain, got '{clock_domain}'"
                )
            }
            Self::DuplicateSpanId { span_id } => {
                write!(f, "duplicate request span id '{span_id}'")
            }
            Self::OverlappingSpans {
                first_span_id,
                second_span_id,
                pid,
            } => write!(
                f,
                "ambiguous overlapping spans '{first_span_id}' and '{second_span_id}' for PID '{pid}'"
            ),
            Self::TooManyOverlaps => {
                f.write_str("span correlation exceeded maximum overlap work budget")
            }
        }
    }
}

impl std::error::Error for CorrelationError {}

fn is_comparable_monotonic_clock_domain(domain: &str) -> bool {
    let trimmed = domain.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower == "unknown" || lower.starts_with("wall"))
}

/// Correlates bounded spans against observations with matching node, VM incarnation, PID, and
/// compatible monotonic clock domain. Intervals are half-open `[start_ns, end_ns)` so adjacent
/// requests never share an endpoint. Overlapping spans on the same `(node, vm_incarnation,
/// clock_domain, pid)` are rejected as ambiguous. This reports temporal overlap only.
///
/// # Errors
/// Returns [`CorrelationError`] when either input exceeds its cap, a span or observation has
/// incomplete identity or a non-monotonic clock domain, duplicate span IDs or overlapping spans
/// exist for the same process identity, or total matches exceed the work budget.
pub fn correlate_request_spans(
    spans: &[RequestSpan],
    observations: &[ProcessObservation],
) -> Result<Vec<SpanCorrelation>, CorrelationError> {
    if spans.len() > MAX_CORRELATION_SPANS {
        return Err(CorrelationError::TooManySpans {
            found: spans.len(),
            limit: MAX_CORRELATION_SPANS,
        });
    }
    if observations.len() > MAX_CORRELATION_OBSERVATIONS {
        return Err(CorrelationError::TooManyObservations {
            found: observations.len(),
            limit: MAX_CORRELATION_OBSERVATIONS,
        });
    }
    validate_request_spans(spans)?;
    let index = index_process_observations(observations)?;
    let mut remaining = MAX_CORRELATION_OBSERVATIONS * 10;
    let mut results = Vec::with_capacity(spans.len());
    for span in spans {
        let key = (
            span.node.as_str(),
            span.vm_incarnation.as_str(),
            span.clock_domain.as_str(),
            span.pid.as_str(),
        );
        let series = index.get(&key).map_or(&[][..], Vec::as_slice);
        let start = series.partition_point(|&(time, _)| time < span.start_ns);
        let end = series.partition_point(|&(time, _)| time < span.end_ns);
        let matching = &series[start..end];
        remaining = remaining
            .checked_sub(matching.len())
            .ok_or(CorrelationError::TooManyOverlaps)?;
        results.push(SpanCorrelation {
            span_id: span.span_id.clone(),
            pid: span.pid.clone(),
            overlapping_observations: matching.len(),
            peak_mailbox_depth: matching.iter().map(|&(_, depth)| depth).max(),
            causal_claim: "temporal_overlap_only",
        });
    }
    Ok(results)
}

fn validate_request_spans(spans: &[RequestSpan]) -> Result<(), CorrelationError> {
    let mut seen_span_ids = BTreeSet::new();
    let mut spans_by_key = BTreeMap::<(&str, &str, &str, &str), Vec<&RequestSpan>>::new();
    for span in spans {
        if span.span_id.trim().is_empty()
            || span.node.trim().is_empty()
            || span.vm_incarnation.trim().is_empty()
            || span.pid.trim().is_empty()
            || span.start_ns >= span.end_ns
        {
            return Err(CorrelationError::InvalidSpan {
                span_id: span.span_id.clone(),
            });
        }
        if !is_comparable_monotonic_clock_domain(&span.clock_domain) {
            return Err(CorrelationError::IncompatibleClockDomain {
                clock_domain: span.clock_domain.clone(),
            });
        }
        if !seen_span_ids.insert(span.span_id.as_str()) {
            return Err(CorrelationError::DuplicateSpanId {
                span_id: span.span_id.clone(),
            });
        }
        spans_by_key
            .entry((
                span.node.as_str(),
                span.vm_incarnation.as_str(),
                span.clock_domain.as_str(),
                span.pid.as_str(),
            ))
            .or_default()
            .push(span);
    }
    for mut group in spans_by_key.into_values() {
        group.sort_by_key(|s| (s.start_ns, s.end_ns, s.span_id.as_str()));
        for pair in group.windows(2) {
            if pair[0].end_ns > pair[1].start_ns {
                return Err(CorrelationError::OverlappingSpans {
                    first_span_id: pair[0].span_id.clone(),
                    second_span_id: pair[1].span_id.clone(),
                    pid: pair[0].pid.clone(),
                });
            }
        }
    }
    Ok(())
}

type ObservationIndex<'a> = BTreeMap<(&'a str, &'a str, &'a str, &'a str), Vec<(i64, u64)>>;

fn index_process_observations(
    observations: &[ProcessObservation],
) -> Result<ObservationIndex<'_>, CorrelationError> {
    let mut index = ObservationIndex::new();
    for obs in observations {
        if obs.node.trim().is_empty()
            || obs.vm_incarnation.trim().is_empty()
            || obs.pid.trim().is_empty()
        {
            return Err(CorrelationError::InvalidObservation {
                detail: "node, vm_incarnation, and pid must be non-empty",
            });
        }
        if !is_comparable_monotonic_clock_domain(&obs.clock_domain) {
            return Err(CorrelationError::IncompatibleClockDomain {
                clock_domain: obs.clock_domain.clone(),
            });
        }
        let key = (
            obs.node.as_str(),
            obs.vm_incarnation.as_str(),
            obs.clock_domain.as_str(),
            obs.pid.as_str(),
        );
        index
            .entry(key)
            .or_default()
            .push((obs.monotonic_ns, obs.mailbox_depth));
    }
    for series in index.values_mut() {
        series.sort_unstable();
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_otp29_tprof_tables_across_all_three_modes() {
        let call_time = "\n****** Process <0.83.0>  --  100.00% of total *** \n\
FUNCTION                             CALLS  TIME (us)  PER CALL  [    %]\n\
'Elixir.MyApp.Orders':handle_call/3      4        120     30.00  [19.35]\n\
'my mod':'my fun'/1                     10        500     50.00  [80.65]\n\
erl_eval:'-expr/6-fun-7-'/1              1          2      2.00  [ 0.32]\n\
                                                  622            [100.0]\n";
        let report = parse_tprof_reader(
            call_time.as_bytes(),
            TprofMode::CallTime,
            &["Elixir.MyApp."],
        )
        .unwrap();
        assert!(report.lab_scope);
        assert_eq!(report.unit, "microseconds");
        assert_eq!(report.skipped_lines, 0);
        assert_eq!(report.entries.len(), 3);
        assert_eq!(report.entries[0].symbol.display, "my mod:my fun/1");
        assert_eq!(report.entries[0].calls, 10);
        assert_eq!(report.entries[0].measurement, 500);
        assert_eq!(report.entries[0].process.as_deref(), Some("<0.83.0>"));
        assert_eq!(
            report.entries[1].symbol.display,
            "MyApp.Orders.handle_call/3"
        );

        let call_count = "\
FUNCTION                             CALLS  [    %]\n\
'Elixir.MyApp.Orders':handle_call/3      4  [28.57]\n\
'my mod':'my fun'/1                     10  [71.43]\n\
                                            [100.0]\n";
        let count_report = parse_tprof_reader(
            call_count.as_bytes(),
            TprofMode::CallCount,
            &["Elixir.MyApp."],
        )
        .unwrap();
        assert!(count_report.lab_scope);
        assert_eq!(count_report.unit, "count");
        assert_eq!(count_report.skipped_lines, 0);
        assert_eq!(count_report.entries.len(), 2);
        assert_eq!(count_report.entries[0].calls, 10);
        assert_eq!(count_report.entries[0].measurement, 10);

        let call_memory = "\n****** Process <0.87.0>  --  100.00% of total *** \n\
FUNCTION                             CALLS  WORDS  PER CALL  [    %]\n\
'Elixir.MyApp.Orders':handle_call/3      4     64     16.00  [16.67]\n\
'my mod':'my fun'/1                     10    320     32.00  [83.33]\n\
                                              384            [100.0]\n";
        let mem_report = parse_tprof_reader(
            call_memory.as_bytes(),
            TprofMode::CallMemory,
            &["Elixir.MyApp."],
        )
        .unwrap();
        assert!(mem_report.lab_scope);
        assert_eq!(mem_report.unit, "words");
        assert_eq!(mem_report.skipped_lines, 0);
        assert_eq!(mem_report.entries[0].measurement, 320);

        // Header/mode contradiction must fail instead of mislabeling units.
        assert!(parse_tprof_reader(call_time.as_bytes(), TprofMode::CallMemory, &[]).is_err());
        assert!(parse_tprof_reader(call_count.as_bytes(), TprofMode::CallTime, &[]).is_err());
    }

    #[test]
    fn preserves_tprof_loss_markers_and_parses_real_otp29_lcnt_tables() {
        let with_loss = "\
tprof encountered an error tracing module hot_mod, was it reloaded or untraced?\n\
FUNCTION CALLS TIME (us) PER CALL [%]\n\
lists:sum/2 5001 225 0.04 [100.00]\n";
        let report = parse_tprof_reader(with_loss.as_bytes(), TprofMode::CallTime, &[]).unwrap();
        assert_eq!(report.loss_markers.len(), 1);
        assert_eq!(report.entries.len(), 1);

        let lcnt_table = "\
      lock  id     type  #tries  #collisions  collisions [%]  time [us]  duration [%] histogram [log2(us)]\n\
     ----- ---    ----- ------- ------------ --------------- ---------- ------------- ---------------------\n\
 proc_main   1 rw_mutex   12000          320          2.6667       4500        0.4500 | xX |\n\
   ets_tab   1    mutex    5000           50          1.0000        900        0.0900 | X  |\n";
        let lcnt = parse_lcnt_reader(lcnt_table.as_bytes()).unwrap();
        assert!(lcnt.lab_scope);
        assert_eq!(lcnt.unit, "microseconds");
        assert_eq!(lcnt.skipped_lines, 0);
        assert_eq!(lcnt.locks.len(), 2);
        assert_eq!(lcnt.locks[0].lock, "proc_main");
        assert_eq!(lcnt.locks[0].tries, 12_000);
        assert_eq!(lcnt.locks[0].collisions, 320);
        assert_eq!(lcnt.locks[0].wait_time_us, 4500);
        assert_eq!(lcnt.locks[1].lock, "ets_tab");
    }

    #[test]
    fn request_span_correlation_rejects_overlap_missing_endpoint_and_bad_clock() {
        assert!(matches!(
            RequestSpan::try_new(
                "s1".into(),
                "n@host".into(),
                "inc-1".into(),
                "beam-mono".into(),
                "<0.9.0>".into(),
                Some(10),
                None,
            ),
            Err(CorrelationError::MissingEndpoint { .. })
        ));
        assert!(matches!(
            RequestSpan::try_new(
                "s1".into(),
                "n@host".into(),
                "inc-1".into(),
                "wall_unix_ms".into(),
                "<0.9.0>".into(),
                Some(10),
                Some(20),
            ),
            Err(CorrelationError::IncompatibleClockDomain { .. })
        ));

        let overlapping = vec![
            RequestSpan {
                span_id: "a".into(),
                node: "n@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                start_ns: 100,
                end_ns: 250,
            },
            RequestSpan {
                span_id: "b".into(),
                node: "n@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                start_ns: 200,
                end_ns: 350,
            },
        ];
        assert!(matches!(
            correlate_request_spans(&overlapping, &[]),
            Err(CorrelationError::OverlappingSpans { .. })
        ));

        // Adjacent half-open spans [100, 200) and [200, 300) are unambiguous and allowed.
        let adjacent = vec![
            RequestSpan {
                span_id: "a".into(),
                node: "n@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                start_ns: 100,
                end_ns: 200,
            },
            RequestSpan {
                span_id: "b".into(),
                node: "n@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                start_ns: 200,
                end_ns: 300,
            },
        ];
        let corr = correlate_request_spans(&adjacent, &[]).unwrap();
        assert_eq!(corr.len(), 2);
        assert_eq!(corr[0].peak_mailbox_depth, None);
    }

    #[test]
    fn wake_to_run_requires_matched_events_and_isolates_nodes() {
        assert!(!SchedulingObservationKind::Idle.supports_wake_to_run_latency());
        assert!(!SchedulingObservationKind::BlockedOsThread.supports_wake_to_run_latency());
        assert!(!SchedulingObservationKind::QueuedBeamProcess.supports_wake_to_run_latency());
        assert!(SchedulingObservationKind::MeasuredWakeToRunDelay.supports_wake_to_run_latency());

        // Unmatched wakeup on node A and run on node B must NOT pair.
        let cross_node = vec![
            WakeRunEvent {
                node: "a@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                monotonic_ns: 1000,
                kind: WakeRunEventKind::Wakeup,
            },
            WakeRunEvent {
                node: "b@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                monotonic_ns: 1200,
                kind: WakeRunEventKind::Run,
            },
        ];
        let unmatched = measure_wake_to_run_delays(&cross_node).unwrap();
        assert_eq!(unmatched.matched_pairs, 0);
        assert_eq!(unmatched.unmatched_wakeups, 1);
        assert_eq!(unmatched.unmatched_runs, 1);
        assert_eq!(unmatched.p99_ns, None);

        // Matched pairs yield exact percentiles.
        let matched = vec![
            WakeRunEvent {
                node: "a@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                monotonic_ns: 1000,
                kind: WakeRunEventKind::Wakeup,
            },
            WakeRunEvent {
                node: "a@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                monotonic_ns: 1250,
                kind: WakeRunEventKind::Run,
            },
            WakeRunEvent {
                node: "a@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                monotonic_ns: 2000,
                kind: WakeRunEventKind::Wakeup,
            },
            WakeRunEvent {
                node: "a@host".into(),
                vm_incarnation: "inc-1".into(),
                clock_domain: "beam-mono".into(),
                pid: "<0.9.0>".into(),
                monotonic_ns: 2900,
                kind: WakeRunEventKind::Run,
            },
        ];
        let summary = measure_wake_to_run_delays(&matched).unwrap();
        assert_eq!(
            summary.observation_kind,
            SchedulingObservationKind::MeasuredWakeToRunDelay
        );
        assert_eq!(summary.matched_pairs, 2);
        assert_eq!(summary.min_ns, Some(250));
        assert_eq!(summary.max_ns, Some(900));
        assert_eq!(summary.p99_ns, Some(900));
    }
}
