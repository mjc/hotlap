//! Scoped lab-only parsers for OTP `tprof` exports, isolated `lcnt` lock contention reports,
//! and bounded scheduling/request-span correlation without inventing causality.

use std::io::{BufReader, Read};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::beam::capture::{SidecarReadError, read_bounded_line};
use crate::beam::symbols::{ParsedBeamSymbol, parse_beam_symbol};

pub const MAX_DIAG_LINE_BYTES: usize = 64 * 1024;
pub const MAX_DIAG_RECORDS: usize = 200_000;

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
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TprofImportReport {
    pub mode: TprofMode,
    pub entries: Vec<TprofEntry>,
    pub skipped_lines: usize,
    pub lab_only_note: &'static str,
}

/// Parses bounded line-delimited `tprof` rows of the form `<mod>:<fun>/<arity> <calls> <value>`.
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, line-length, or record-count limits.
pub fn parse_tprof_reader<R: Read>(
    reader: R,
    mode: TprofMode,
    app_prefixes: &[&str],
) -> Result<TprofImportReport, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut entries = Vec::new();
    let mut skipped_lines = 0_usize;
    let mut line_no = 0_usize;
    let unit = mode.unit_str().to_owned();

    loop {
        line_buf.clear();
        let n = read_bounded_line(&mut buf, &mut line_buf, MAX_DIAG_LINE_BYTES, line_no + 1)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let Ok(raw) = std::str::from_utf8(&line_buf) else {
            skipped_lines += 1;
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(mfa), Some(calls_s), Some(val_s)) = (parts.next(), parts.next(), parts.next())
        else {
            skipped_lines += 1;
            continue;
        };
        let (Ok(calls), Ok(measurement)) = (calls_s.parse::<u64>(), val_s.parse::<u64>()) else {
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
        });
    }
    entries.sort_by(|a, b| {
        b.measurement
            .cmp(&a.measurement)
            .then_with(|| b.calls.cmp(&a.calls))
    });
    Ok(TprofImportReport {
        mode,
        entries,
        skipped_lines,
        lab_only_note: "OTP tprof uses call tracing; treat results as lab-only and do not sum with sampled CPU weights.",
    })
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
    pub locks: Vec<LcntLockEntry>,
    pub skipped_lines: usize,
    pub lab_only_note: &'static str,
}

/// Parses bounded line-delimited `lcnt` rows of the form `<lock> <tries> <collisions> <wait_us>`.
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, line-length, or record-count limits.
pub fn parse_lcnt_reader<R: Read>(reader: R) -> Result<LcntImportReport, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut locks = Vec::new();
    let mut skipped_lines = 0_usize;
    let mut line_no = 0_usize;

    loop {
        line_buf.clear();
        let n = read_bounded_line(&mut buf, &mut line_buf, MAX_DIAG_LINE_BYTES, line_no + 1)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let Ok(raw) = std::str::from_utf8(&line_buf) else {
            skipped_lines += 1;
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(lock), Some(tries_s), Some(col_s), Some(wait_s)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            skipped_lines += 1;
            continue;
        };
        let (Ok(tries), Ok(collisions), Ok(wait_time_us)) = (
            tries_s.parse::<u64>(),
            col_s.parse::<u64>(),
            wait_s.parse::<u64>(),
        ) else {
            skipped_lines += 1;
            continue;
        };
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
    });
    Ok(LcntImportReport {
        locks,
        skipped_lines,
        lab_only_note: "lcnt lock contention comes from isolated ERTS lock instrumentation; do not combine with OS futex waits.",
    })
}

/// Preexisting monotonic request span correlated against BEAM process snapshots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RequestSpan {
    pub span_id: String,
    pub pid: String,
    pub start_ns: u64,
    pub end_ns: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessObservation {
    pub pid: String,
    pub monotonic_ns: u64,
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

/// Correlates preexisting request spans with process observations purely by matching PID and
/// monotonic interval overlap. Never asserts causality.
#[must_use]
pub fn correlate_request_spans(
    spans: &[RequestSpan],
    observations: &[ProcessObservation],
) -> Vec<SpanCorrelation> {
    spans
        .iter()
        .map(|span| {
            let mut count = 0_usize;
            let mut peak: Option<u64> = None;
            for obs in observations {
                if obs.pid == span.pid
                    && obs.monotonic_ns >= span.start_ns
                    && obs.monotonic_ns <= span.end_ns
                {
                    count += 1;
                    peak = Some(peak.map_or(obs.mailbox_depth, |p| p.max(obs.mailbox_depth)));
                }
            }
            SpanCorrelation {
                span_id: span.span_id.clone(),
                pid: span.pid.clone(),
                overlapping_observations: count,
                peak_mailbox_depth: peak,
                causal_claim: "temporal_overlap_only",
            }
        })
        .collect()
}
