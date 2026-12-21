use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";
pub const STITCH_LOG_FILE: &str = "profile.raw.task-stitch.jsonl";
pub const STACKS_STITCHED_FOLDED: &str = "stacks.stitched.folded";
pub const DEFAULT_LONG_POLL_THRESHOLDS_NS: [u64; 3] = [
    1_000_000,  // 1 ms
    5_000_000,  // 5 ms
    10_000_000, // 10 ms
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPollInterval {
    pub tid: u64,
    pub start_ns: u128,
    pub end_ns: u128,
    pub task_id: u64,
    pub label: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TaskStitchLifecycleEvent {
    Spawn {
        tid: u64,
        ts_ns: u128,
        task_id: u64,
        label: String,
    },
    Terminate {
        tid: u64,
        ts_ns: u128,
        task_id: u64,
    },
}

#[derive(Deserialize)]
struct RawLifecycleEvent {
    kind: String,
    tid: u64,
    ts_ns: u128,
    task_id: u64,
    label: Option<String>,
}

impl RawLifecycleEvent {
    fn into_event(self) -> Result<TaskStitchLifecycleEvent, String> {
        match self.kind.as_str() {
            "spawn" => Ok(TaskStitchLifecycleEvent::Spawn {
                tid: self.tid,
                ts_ns: self.ts_ns,
                task_id: self.task_id,
                label: self
                    .label
                    .ok_or_else(|| "missing 'label' field in spawn lifecycle event".to_owned())?,
            }),
            "terminate" => Ok(TaskStitchLifecycleEvent::Terminate {
                tid: self.tid,
                ts_ns: self.ts_ns,
                task_id: self.task_id,
            }),
            other => Err(format!("unsupported lifecycle event kind '{other}'")),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PollDurationStats {
    pub count: usize,
    pub total_busy_ns: u128,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p99_9_ns: u64,
    pub max_ns: u64,
    /// Number of polls with duration `>= threshold_ns`, keyed by threshold in nanoseconds.
    pub long_polls: BTreeMap<u64, usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPollSummary {
    pub task_id: u64,
    pub label: String,
    pub stats: PollDurationStats,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerBalanceSummary {
    pub tid: u64,
    pub poll_count: usize,
    pub total_busy_ns: u128,
    pub share_pct: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StitchLogSummary {
    pub overall: PollDurationStats,
    pub by_task: Vec<TaskPollSummary>,
    pub workers: Vec<WorkerBalanceSummary>,
    pub spawn_events: usize,
    pub terminate_events: usize,
    pub skipped_reversed_intervals: usize,
    pub truncated_tail_dropped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl StitchLogSummary {
    /// Renders a concise human-readable report of poll latency tails and worker balance.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "polls={} total_busy_ns={} p50_ns={} p95_ns={} p99_ns={} p99_9_ns={} max_ns={}",
            self.overall.count,
            self.overall.total_busy_ns,
            self.overall.p50_ns,
            self.overall.p95_ns,
            self.overall.p99_ns,
            self.overall.p99_9_ns,
            self.overall.max_ns
        );
        if !self.overall.long_polls.is_empty() {
            let parts = self
                .overall
                .long_polls
                .iter()
                .map(|(threshold, count)| format!(">={threshold}ns={count}"))
                .collect::<Vec<_>>()
                .join(" ");
            let _ = writeln!(out, "long_polls: {parts}");
        }
        if self.spawn_events > 0 || self.terminate_events > 0 {
            let _ = writeln!(
                out,
                "lifecycle: spawns={} terminates={}",
                self.spawn_events, self.terminate_events
            );
        }
        if !self.workers.is_empty() {
            out.push_str("\nWorkers\n");
            for worker in &self.workers {
                let _ = writeln!(
                    out,
                    "tid {:>6} polls={:>6} busy_ns={} share={:.1}%",
                    worker.tid, worker.poll_count, worker.total_busy_ns, worker.share_pct
                );
            }
        }
        if !self.by_task.is_empty() {
            out.push_str("\nTop tasks by busy duration\n");
            for task in self.by_task.iter().take(25) {
                let _ = writeln!(
                    out,
                    "task {:>6} polls={:>6} busy_ns={} p50_ns={} p95_ns={} p99_ns={} max_ns={}  {}",
                    task.task_id,
                    task.stats.count,
                    task.stats.total_busy_ns,
                    task.stats.p50_ns,
                    task.stats.p95_ns,
                    task.stats.p99_ns,
                    task.stats.max_ns,
                    crate::folded::printable_field(&task.label),
                );
            }
        }
        if !self.warnings.is_empty() {
            out.push_str("\nWarnings\n");
            for warning in &self.warnings {
                let _ = writeln!(out, "- {}", crate::folded::printable_field(warning));
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StitchStats {
    pub intervals_loaded: usize,
    pub total_blocked_ns: u64,
    pub stitched_ns: u64,
    pub matched_samples: usize,
    #[serde(default)]
    pub truncated_tail_dropped: bool,
}

#[derive(Deserialize)]
struct KindTag<'a> {
    kind: Option<&'a str>,
}

type PollsByThread = HashMap<u64, Vec<(TaskPollInterval, Option<usize>)>>;

#[derive(Clone, Debug, Default)]
pub struct TaskStitchIndex {
    by_tid: PollsByThread,
    intervals_loaded: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
    truncated_tail_dropped: bool,
    warnings: Vec<String>,
}

fn nearest_rank_percentile(sorted: &[u64], permille: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = sorted.len().saturating_mul(permille).div_ceil(1000);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn compute_duration_stats(mut durations: Vec<u64>, thresholds_ns: &[u64]) -> PollDurationStats {
    durations.sort_unstable();
    let total_busy_ns = durations.iter().map(|&d| u128::from(d)).sum();
    let mut long_polls = BTreeMap::new();
    for &threshold in thresholds_ns {
        let start = durations.partition_point(|&d| d < threshold);
        long_polls.insert(threshold, durations.len() - start);
    }
    PollDurationStats {
        count: durations.len(),
        total_busy_ns,
        p50_ns: nearest_rank_percentile(&durations, 500),
        p95_ns: nearest_rank_percentile(&durations, 950),
        p99_ns: nearest_rank_percentile(&durations, 990),
        p99_9_ns: nearest_rank_percentile(&durations, 999),
        max_ns: durations.last().copied().unwrap_or(0),
        long_polls,
    }
}

fn is_truncated_tail_slice(tail: &[u8]) -> bool {
    if tail.iter().all(u8::is_ascii_whitespace) {
        return false;
    }
    serde_json::from_slice::<KindTag<'_>>(tail).is_err_and(|err| err.is_eof())
        || serde_json::from_slice::<TaskPollInterval>(tail).is_err_and(|err| err.is_eof())
        || serde_json::from_slice::<RawLifecycleEvent>(tail).is_err_and(|err| err.is_eof())
}

fn is_default_location_label(label: &str) -> bool {
    let mut parts = label.rsplitn(3, ':');
    let (Some(col), Some(line), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !file.is_empty()
        && !line.is_empty()
        && !col.is_empty()
        && line.bytes().all(|b| b.is_ascii_digit())
        && col.bytes().all(|b| b.is_ascii_digit())
}

impl TaskStitchIndex {
    /// Loads poll intervals (and counts optional lifecycle records) from a JSONL file emitted by
    /// `hotlap-tokio`. Tolerates a single EOF-truncated trailing line (recording a warning).
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the file cannot be read or contains malformed JSON lines.
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let mut bytes = std::fs::read(path)?;
        let mut truncated_tail_dropped = false;
        let mut truncated_line_no = None;
        // A recorder deadline or process exit without `flush()` can cut off the
        // final buffered JSONL line. Keep the raw file and all complete records intact.
        if !bytes.ends_with(b"\n") {
            let tail_start = bytes
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |last| last + 1);
            if is_truncated_tail_slice(&bytes[tail_start..]) {
                let line_no = memchr::memchr_iter(b'\n', &bytes[..tail_start]).count() + 1;
                bytes.truncate(tail_start);
                truncated_tail_dropped = true;
                truncated_line_no = Some(line_no);
            }
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut index = Self::from_jsonl(text)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        if truncated_tail_dropped {
            index.truncated_tail_dropped = true;
            index.warnings.push(format!(
                "ignored truncated trailing task stitch JSONL line (line {})",
                truncated_line_no.unwrap_or(1)
            ));
        }
        Ok(index)
    }

    /// Parses JSONL poll interval records (and optional lifecycle records) into a sorted per-TID
    /// lookup index. Tolerates a single EOF-truncated trailing line without a newline terminator.
    ///
    /// # Errors
    ///
    /// Returns an error if any complete non-empty line fails JSON deserialization or has an
    /// unsupported `kind`.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, String> {
        let mut truncated_tail_dropped = false;
        let mut truncated_line_no = None;
        let body = if jsonl.ends_with('\n') {
            jsonl
        } else {
            let tail_start = jsonl.rfind('\n').map_or(0, |last| last + 1);
            if is_truncated_tail_slice(&jsonl.as_bytes()[tail_start..]) {
                truncated_tail_dropped = true;
                truncated_line_no =
                    Some(memchr::memchr_iter(b'\n', &jsonl.as_bytes()[..tail_start]).count() + 1);
                &jsonl[..tail_start]
            } else {
                jsonl
            }
        };

        let mut by_tid = PollsByThread::new();
        let mut count = 0usize;
        let mut spawn_events = 0usize;
        let mut terminate_events = 0usize;
        let mut skipped_reversed_intervals = 0usize;
        for (line_idx, raw) in body.lines().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let tag: KindTag<'_> = serde_json::from_str(trimmed).map_err(|err| {
                format!("invalid task stitch JSON on line {}: {err}", line_idx + 1)
            })?;
            match tag.kind {
                Some("spawn" | "terminate") => {
                    let raw: RawLifecycleEvent = serde_json::from_str(trimmed).map_err(|err| {
                        format!(
                            "invalid task stitch lifecycle JSON on line {}: {err}",
                            line_idx + 1
                        )
                    })?;
                    let event = raw.into_event().map_err(|err| {
                        format!(
                            "invalid task stitch lifecycle JSON on line {}: {err}",
                            line_idx + 1
                        )
                    })?;
                    match event {
                        TaskStitchLifecycleEvent::Spawn { .. } => spawn_events += 1,
                        TaskStitchLifecycleEvent::Terminate { .. } => terminate_events += 1,
                    }
                    continue;
                }
                Some("clock_anchor") => continue,
                Some(other) => {
                    return Err(format!(
                        "unsupported task stitch record kind '{other}' on line {}",
                        line_idx + 1
                    ));
                }
                None => {}
            }
            let interval: TaskPollInterval = serde_json::from_str(trimmed).map_err(|err| {
                format!("invalid task stitch JSON on line {}: {err}", line_idx + 1)
            })?;
            if interval.end_ns < interval.start_ns {
                skipped_reversed_intervals += 1;
                continue;
            }
            by_tid
                .entry(interval.tid)
                .or_default()
                .push((interval, None));
            count += 1;
        }
        for list in by_tid.values_mut() {
            list.sort_by_key(|(iv, _)| (iv.start_ns, std::cmp::Reverse(iv.end_ns)));
            // Link to the nearest earlier poll ending later. This skips expired
            // siblings and keeps gap lookups bounded by the nesting depth.
            for i in 1..list.len() {
                let mut parent = Some(i - 1);
                while let Some(j) = parent {
                    if list[j].0.end_ns > list[i].0.end_ns {
                        break;
                    }
                    parent = list[j].1;
                }
                list[i].1 = parent;
            }
        }
        let mut warnings = Vec::new();
        if truncated_tail_dropped {
            warnings.push(format!(
                "ignored truncated trailing task stitch JSONL line (line {})",
                truncated_line_no.unwrap_or(1)
            ));
        }
        Ok(Self {
            by_tid,
            intervals_loaded: count,
            spawn_events,
            terminate_events,
            skipped_reversed_intervals,
            truncated_tail_dropped,
            warnings,
        })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.intervals_loaded == 0
    }

    #[must_use]
    pub fn intervals_loaded(&self) -> usize {
        self.intervals_loaded
    }

    #[must_use]
    pub fn spawn_events(&self) -> usize {
        self.spawn_events
    }

    #[must_use]
    pub fn terminate_events(&self) -> usize {
        self.terminate_events
    }

    #[must_use]
    pub fn truncated_tail_dropped(&self) -> bool {
        self.truncated_tail_dropped
    }

    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Computes overall and per-task poll latency percentiles, long-poll counts, and per-worker
    /// balance from the loaded intervals.
    #[must_use]
    pub fn summarize(&self, long_poll_thresholds_ns: &[u64]) -> StitchLogSummary {
        let mut all_durations = Vec::with_capacity(self.intervals_loaded);
        let mut by_task_raw: HashMap<u64, (String, Vec<u64>)> = HashMap::new();
        let mut by_worker_raw: HashMap<u64, (usize, u128)> = HashMap::new();

        for (&tid, list) in &self.by_tid {
            let worker_entry = by_worker_raw.entry(tid).or_default();
            for (iv, _) in list {
                let dur_ns = u64::try_from(iv.end_ns - iv.start_ns).unwrap_or(u64::MAX);
                all_durations.push(dur_ns);
                worker_entry.0 += 1;
                worker_entry.1 = worker_entry.1.saturating_add(u128::from(dur_ns));

                let task_entry = by_task_raw
                    .entry(iv.task_id)
                    .or_insert_with(|| (iv.label.clone(), Vec::new()));
                if is_default_location_label(&task_entry.0) && !is_default_location_label(&iv.label)
                {
                    task_entry.0.clone_from(&iv.label);
                }
                task_entry.1.push(dur_ns);
            }
        }

        let overall = compute_duration_stats(all_durations, long_poll_thresholds_ns);
        let mut by_task = by_task_raw
            .into_iter()
            .map(|(task_id, (label, durations))| TaskPollSummary {
                task_id,
                label,
                stats: compute_duration_stats(durations, long_poll_thresholds_ns),
            })
            .collect::<Vec<_>>();
        by_task.sort_by(|left, right| {
            right
                .stats
                .total_busy_ns
                .cmp(&left.stats.total_busy_ns)
                .then_with(|| right.stats.count.cmp(&left.stats.count))
                .then_with(|| left.task_id.cmp(&right.task_id))
        });

        let total_busy = overall.total_busy_ns;
        let mut workers = by_worker_raw
            .into_iter()
            .map(|(tid, (poll_count, total_busy_ns))| {
                #[allow(clippy::cast_precision_loss)]
                let share_pct = if total_busy == 0 {
                    0.0
                } else {
                    (total_busy_ns as f64 / total_busy as f64) * 100.0
                };
                WorkerBalanceSummary {
                    tid,
                    poll_count,
                    total_busy_ns,
                    share_pct,
                }
            })
            .collect::<Vec<_>>();
        workers.sort_by(|left, right| {
            right
                .total_busy_ns
                .cmp(&left.total_busy_ns)
                .then_with(|| right.poll_count.cmp(&left.poll_count))
                .then_with(|| left.tid.cmp(&right.tid))
        });

        StitchLogSummary {
            overall,
            by_task,
            workers,
            spawn_events: self.spawn_events,
            terminate_events: self.terminate_events,
            skipped_reversed_intervals: self.skipped_reversed_intervals,
            truncated_tail_dropped: self.truncated_tail_dropped,
            warnings: self.warnings.clone(),
        }
    }

    /// Finds the active poll interval on `tid` containing `abs_unix_ns`.
    #[must_use]
    pub fn find(&self, tid: u64, abs_unix_ns: u128) -> Option<&TaskPollInterval> {
        let list = self.by_tid.get(&tid)?;
        let pos = list.partition_point(|(iv, _)| iv.start_ns <= abs_unix_ns);
        let mut i = pos.checked_sub(1)?;
        loop {
            let (candidate, parent) = &list[i];
            if abs_unix_ns <= candidate.end_ns {
                return Some(candidate);
            }
            i = (*parent)?;
        }
    }

    fn poll_for_wait(&self, tid: u64, start: u128, duration: u64) -> Option<&TaskPollInterval> {
        // The trace's wall-clock origin is printed to milliseconds. Allow
        // that shift at either edge, but require the same poll to cover the
        // midpoint throughout the uncertainty window and be long enough.
        const MS: u128 = 1_000_000;
        let duration = u128::from(duration);
        let mid = start.checked_add(duration / 2)?;
        let end = start.checked_add(duration)?;
        let poll = self.find(tid, mid)?;
        (poll.end_ns - poll.start_ns >= duration
            && mid - poll.start_ns >= MS
            && poll.end_ns - mid >= MS
            && poll.start_ns.saturating_sub(start) <= MS
            && end.saturating_sub(poll.end_ns) <= MS)
            .then_some(poll)
    }
}

/// Inserts `[task] <label>` at the innermost runtime poll boundary inside an OS worker-thread stack.
#[must_use]
pub fn inject_task_frame(frames: &[String], task_label: &str) -> Vec<String> {
    let mut insert_at = frames.len();
    if let Some((idx, _)) = frames.iter().enumerate().rev().find(|(_, frame)| {
        frame.contains("tokio::runtime::task::raw::poll")
            || frame.contains("worker::Context::run_task")
            || frame.contains("task::harness::Harness")
            || frame.contains("task::harness::poll_future")
            || frame.contains("task::core::Core")
    }) {
        insert_at = idx + 1;
    } else if let Some((idx, _)) = frames.iter().enumerate().find(|(_, frame)| {
        frame.contains("thread::sleep")
            || frame.contains("thread::functions::sleep")
            || frame.contains("__semwait_signal")
    }) {
        insert_at = idx;
    }
    let mut out = Vec::with_capacity(frames.len() + 1);
    out.extend_from_slice(&frames[..insert_at]);
    out.push(format!("[task] {task_label}"));
    out.extend_from_slice(&frames[insert_at..]);
    out
}

/// Parses an RFC 3339 / ISO 8601 timestamp (as emitted by `xctrace export --toc` `<start-date>`)
/// into Unix epoch nanoseconds without adding an external datetime dependency.
#[must_use]
pub fn parse_iso8601_unix_ns(input: &str) -> Option<u128> {
    let trimmed = input.trim();
    let (date_part, rest) = trimmed.split_once('T')?;
    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;

    let (time_part, offset_secs): (&str, i64) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else if let Some(idx) = rest.rfind(['+', '-']) {
        let sign = if rest.as_bytes()[idx] == b'+' { 1 } else { -1 };
        let off = &rest[idx + 1..];
        let (oh, om) = off.split_once(':')?;
        let secs = oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60;
        (&rest[..idx], sign * secs)
    } else {
        (rest, 0)
    };

    let (hms, frac_ns) = if let Some((left, right)) = time_part.split_once('.') {
        let mut digits = right.chars().take(9).collect::<String>();
        while digits.len() < 9 {
            digits.push('0');
        }
        (left, digits.parse::<u128>().ok()?)
    } else {
        (time_part, 0_u128)
    };
    let mut t_it = hms.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let minute: i64 = t_it.next()?.parse().ok()?;
    let second: i64 = t_it.next()?.parse().ok()?;

    let days = days_from_civil(year, month, day)?;
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    if total_secs < 0 {
        return None;
    }
    u128::try_from(total_secs)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(frac_ns)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Extracts `<start-date>` from `xctrace export --toc` XML and converts it to Unix epoch ns.
#[must_use]
pub fn parse_xctrace_toc_start_ns(toc_xml: &str) -> Option<u128> {
    let doc = roxmltree::Document::parse(toc_xml).ok()?;
    let node = doc.descendants().find(|n| n.has_tag_name("start-date"))?;
    parse_iso8601_unix_ns(node.text()?)
}

/// Analyzes a `HOTLAP_STITCH_LOG` JSONL file for poll latency tails, long-poll counts,
/// lifecycle counts, and per-worker balance.
///
/// # Errors
///
/// Returns an `io::Error` if the file cannot be read or contains malformed non-tail JSON lines.
pub fn analyze_stitch_log_path(
    path: &Path,
    long_poll_thresholds_ns: &[u64],
) -> std::io::Result<StitchLogSummary> {
    let index = TaskStitchIndex::from_path(path)?;
    Ok(index.summarize(long_poll_thresholds_ns))
}

/// Analyzes `HOTLAP_STITCH_LOG` JSONL text for poll latency tails, long-poll counts,
/// lifecycle counts, and per-worker balance.
///
/// # Errors
///
/// Returns an error if any complete non-empty line fails JSON deserialization or has an
/// unsupported `kind`.
pub fn analyze_stitch_jsonl(
    jsonl: &str,
    long_poll_thresholds_ns: &[u64],
) -> Result<StitchLogSummary, String> {
    let index = TaskStitchIndex::from_jsonl(jsonl)?;
    Ok(index.summarize(long_poll_thresholds_ns))
}

/// Stitches `hotlap-tokio` poll intervals into `xctrace` System Trace `Blocked` intervals,
/// demangling Rust and C++ symbols in-process with `addr2line::demangle_auto`.
///
/// # Errors
///
/// Returns an error if the target PID is missing or the scheduler exports are invalid.
pub fn stitch_xctrace_trace(
    trace_start_unix_ns: u128,
    thread_state_xml: &str,
    switch_sample_xml: &str,
    index: &TaskStitchIndex,
    target_pid: Option<u32>,
) -> Result<(String, StitchStats), String> {
    let pid = target_pid.ok_or("missing xctrace target PID")?;
    let mut folded = BTreeMap::<String, u64>::new();
    let mut stats = StitchStats {
        intervals_loaded: index.intervals_loaded(),
        truncated_tail_dropped: index.truncated_tail_dropped(),
        ..StitchStats::default()
    };
    let (scheduler, _) = crate::parsers::xctrace::visit_blocked_stacks(
        thread_state_xml,
        switch_sample_xml,
        pid,
        |interval, name, outcome| {
            let tid = interval.tid;
            let dur = interval.duration_ns;
            if dur == 0 {
                return Ok(());
            }
            let mut key = format!("{} (tid:{tid});", crate::folded::escape_frame(name));
            let start = trace_start_unix_ns.saturating_add(u128::from(interval.start_ns));
            if let Ok(stack) = outcome
                && let Some(poll) = index.poll_for_wait(tid, start, dur)
            {
                let frames = stack.split(';').map(str::to_owned).collect::<Vec<_>>();
                let label = crate::folded::task_frame(&poll.label);
                key.push_str(&inject_task_frame(&frames, &label).join(";"));
                stats.stitched_ns += dur;
                stats.matched_samples += 1;
            } else {
                key.push_str(outcome.unwrap_or_else(|label| label));
            }
            *folded.entry(key).or_default() += dur;
            Ok(())
        },
    )?;
    stats.total_blocked_ns = scheduler.total_blocked_ns;

    let mut out = String::new();
    for (stack, weight) in folded {
        use std::fmt::Write as _;
        let _ = writeln!(out, "{stack} {weight}");
    }
    Ok((out, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso8601_offsets_and_utc() {
        let utc = parse_iso8601_unix_ns("2026-12-20T22:36:20.439Z").unwrap();
        let tz = parse_iso8601_unix_ns("2026-12-20T15:36:20.439-07:00").unwrap();
        assert_eq!(utc, tz);
    }

    #[test]
    fn index_finds_active_interval_by_tid_and_timestamp() {
        let jsonl = r#"{"tid":42,"start_ns":100,"end_ns":200,"task_id":7,"label":"db_query"}
{"tid":42,"start_ns":250,"end_ns":400,"task_id":8,"label":"http_write"}
"#;
        let index = TaskStitchIndex::from_jsonl(jsonl).unwrap();
        assert_eq!(index.intervals_loaded(), 2);
        assert_eq!(index.find(42, 150).unwrap().label, "db_query");
        assert!(index.find(42, 225).is_none());
        assert_eq!(index.find(42, 400).unwrap().label, "http_write");
        assert!(index.find(99, 150).is_none());
    }

    #[test]
    fn interrupted_file_keeps_complete_polls_but_rejects_malformed_lines() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let poll = r#"{"tid":1,"start_ns":0,"end_ns":20,"task_id":1,"label":"a"}"#;
        std::fs::write(file.path(), format!("{poll}\n{{\"tid\":")).unwrap();
        assert_eq!(
            TaskStitchIndex::from_path(file.path())
                .unwrap()
                .intervals_loaded(),
            1
        );
        std::fs::write(file.path(), format!("{poll}\n{{\"tid\":\n")).unwrap();
        assert!(TaskStitchIndex::from_path(file.path()).is_err());
    }

    #[test]
    fn tolerates_truncated_tail_with_warning_including_single_line_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let poll = r#"{"tid":1,"start_ns":0,"end_ns":20,"task_id":1,"label":"a"}"#;
        std::fs::write(file.path(), format!("{poll}\n{{\"tid\":")).unwrap();
        let index = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(index.intervals_loaded(), 1);
        assert!(index.truncated_tail_dropped());
        assert_eq!(index.warnings().len(), 1);
        assert!(
            index.warnings()[0].contains("line 2"),
            "{:?}",
            index.warnings()
        );

        let summary =
            analyze_stitch_log_path(file.path(), &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert!(summary.truncated_tail_dropped);
        assert_eq!(summary.overall.count, 1);
        assert_eq!(summary.warnings.len(), 1);

        // Single truncated line with no newline at all is also tolerated.
        std::fs::write(file.path(), r#"{"tid":1,"start_ns":0"#).unwrap();
        let single = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(single.intervals_loaded(), 0);
        assert!(single.truncated_tail_dropped());
        assert!(
            single.warnings()[0].contains("line 1"),
            "{:?}",
            single.warnings()
        );

        // Type mismatch without EOF is still rejected.
        std::fs::write(file.path(), r#"{"tid":"oops"}"#).unwrap();
        assert!(TaskStitchIndex::from_path(file.path()).is_err());
    }

    #[test]
    fn summarizes_percentiles_long_polls_workers_and_lifecycle_events() {
        use std::fmt::Write as _;
        let mut jsonl = String::new();
        // 100 polls across 2 workers: task 1 has 90 polls (1..=90 ms * 0.01 = 10..=900 us),
        // task 2 has 10 polls (1000..=10000 us = 1..=10 ms).
        // Total = 100 polls: sorted durations are 10us, 20us, ..., 900us, 1ms, 2ms, ..., 10ms.
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"spawn","tid":10,"ts_ns":1,"task_id":1,"label":"src/lib.rs:10:5"}}"#
        );
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"spawn","tid":20,"ts_ns":2,"task_id":2,"label":"slow_job"}}"#
        );
        for i in 1..=90_u128 {
            let dur = i * 10_000; // 10 us .. 900 us
            let label = if i == 1 {
                "src/lib.rs:10:5"
            } else {
                "fast_job"
            };
            let _ = writeln!(
                jsonl,
                r#"{{"tid":10,"start_ns":{},"end_ns":{},"task_id":1,"label":"{label}"}}"#,
                i * 100_000,
                i * 100_000 + dur
            );
        }
        for i in 1..=10_u128 {
            let dur = i * 1_000_000; // 1 ms .. 10 ms
            let _ = writeln!(
                jsonl,
                r#"{{"tid":20,"start_ns":{},"end_ns":{},"task_id":2,"label":"slow_job"}}"#,
                i * 20_000_000,
                i * 20_000_000 + dur
            );
        }
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"terminate","tid":10,"ts_ns":999,"task_id":1}}"#
        );
        // Reversed interval should be skipped and counted.
        let _ = writeln!(
            jsonl,
            r#"{{"tid":10,"start_ns":500,"end_ns":400,"task_id":1,"label":"fast_job"}}"#
        );

        let summary = analyze_stitch_jsonl(&jsonl, &[1_000_000, 5_000_000, 10_000_000]).unwrap();
        assert_eq!(summary.spawn_events, 2);
        assert_eq!(summary.terminate_events, 1);
        assert_eq!(summary.skipped_reversed_intervals, 1);
        assert!(!summary.truncated_tail_dropped);
        assert_eq!(summary.overall.count, 100);
        assert_eq!(summary.overall.p50_ns, 500_000);
        assert_eq!(summary.overall.p95_ns, 5_000_000);
        assert_eq!(summary.overall.p99_ns, 9_000_000);
        assert_eq!(summary.overall.p99_9_ns, 10_000_000);
        assert_eq!(summary.overall.max_ns, 10_000_000);
        assert_eq!(summary.overall.long_polls[&1_000_000], 10);
        assert_eq!(summary.overall.long_polls[&5_000_000], 6);
        assert_eq!(summary.overall.long_polls[&10_000_000], 1);

        // Task 2 has 55 ms total busy; Task 1 has 40.95 ms total busy.
        assert_eq!(summary.by_task.len(), 2);
        assert_eq!(summary.by_task[0].task_id, 2);
        assert_eq!(summary.by_task[0].label, "slow_job");
        assert_eq!(summary.by_task[0].stats.total_busy_ns, 55_000_000);
        assert_eq!(summary.by_task[1].task_id, 1);
        assert_eq!(summary.by_task[1].label, "fast_job");
        assert_eq!(summary.by_task[1].stats.total_busy_ns, 40_950_000);

        // Worker 20 (55 ms) vs Worker 10 (40.95 ms).
        assert_eq!(summary.workers.len(), 2);
        assert_eq!(summary.workers[0].tid, 20);
        assert_eq!(summary.workers[0].poll_count, 10);
        assert!((summary.workers[0].share_pct - 57.321_521_6).abs() < 1e-6);
        assert_eq!(summary.workers[1].tid, 10);
        assert_eq!(summary.workers[1].poll_count, 90);

        let text = summary.text();
        assert!(text.contains("polls=100"), "{text}");
        assert!(text.contains("lifecycle: spawns=2 terminates=1"), "{text}");
        assert!(text.contains("fast_job"), "{text}");
        assert!(text.contains("slow_job"), "{text}");
    }

    #[test]
    fn resumes_outer_poll_after_nested_polls_end() {
        let index = TaskStitchIndex::from_jsonl(
            r#"{"tid":1,"start_ns":0,"end_ns":20,"task_id":1,"label":"outer"}
{"tid":1,"start_ns":2,"end_ns":3,"task_id":3,"label":"inner"}
{"tid":1,"start_ns":2,"end_ns":5,"task_id":2,"label":"middle"}"#,
        )
        .unwrap();
        assert_eq!(index.find(1, 2).unwrap().task_id, 3);
        assert_eq!(index.find(1, 4).unwrap().task_id, 2);
        assert_eq!(index.find(1, 10).unwrap().task_id, 1);
        assert!(index.find(1, 21).is_none());
    }

    #[test]
    fn injects_task_frame_at_tokio_poll_boundary() {
        let frames = vec![
            "thread_start".to_owned(),
            "tokio::runtime::task::raw::poll::<BlockingTask<Launch>>".to_owned(),
            "tokio::runtime::scheduler::multi_thread::worker::run".to_owned(),
            "tokio::runtime::task::raw::poll::<Instrumented<app_task>>".to_owned(),
            "app_task".to_owned(),
            "std::thread::functions::sleep".to_owned(),
            "__semwait_signal".to_owned(),
        ];
        let stitched = inject_task_frame(&frames, "blocking_poll_task");
        assert_eq!(stitched[4], "[task] blocking_poll_task");
        assert_eq!(stitched[5], "app_task");
    }

    #[test]
    fn stitch_preserves_exact_os_join_and_unattributed_weights() {
        let scheduler = r#"<trace>
<row><start-time>0</start-time><thread id="t" fmt="worker (0x2a)"><tid>42</tid></thread><thread-state id="b">Blocked</thread-state><duration>100</duration><process id="p"><pid>7</pid></process></row>
<row><start-time>10000000</start-time><thread ref="t"/><thread-state ref="b"/><duration>2000000</duration><process ref="p"/></row>
<row><start-time>20000000</start-time><thread ref="t"/><thread-state ref="b"/><duration>3000000</duration><process ref="p"/></row>
<row><start-time>30000000</start-time><thread ref="t"/><thread-state ref="b"/><duration>4000000</duration><process ref="p"/></row>
</trace>"#;
        let switches = r#"<trace>
<row><event-time>9999999</event-time><thread id="t"><tid>42</tid></thread><process id="p"><pid>7</pid></process><thread-state>Blocked</thread-state><tagged-backtrace id="s"><frame name="unrelated"/></tagged-backtrace></row>
<row><event-time>20000000</event-time><thread ref="t"/><process ref="p"/><thread-state>Runnable</thread-state><tagged-backtrace ref="s"/></row>
<row><event-time>30000000</event-time><thread ref="t"/><process ref="p"/><thread-state>Blocked</thread-state><sentinel/></row>
</trace>"#;
        let polls = TaskStitchIndex::from_jsonl(
            r#"{"tid":42,"start_ns":0,"end_ns":50000000,"task_id":3,"label":"read"}"#,
        )
        .unwrap();
        let (folded, stats) =
            stitch_xctrace_trace(0, scheduler, switches, &polls, Some(7)).unwrap();
        assert_eq!(stats.total_blocked_ns, 9_000_000);
        assert_eq!(stats.matched_samples, 0);
        assert_eq!(stats.stitched_ns, 0);
        assert_eq!(
            folded,
            "worker (tid:42);[conflict:state] 3000000\nworker (tid:42);[unmatched:missing_stack] 4000000\nworker (tid:42);[unmatched:no_sample] 2000000\n"
        );
    }

    #[test]
    fn stitches_xctrace_blocked_interval_with_demangled_frames() {
        let start_ns = parse_iso8601_unix_ns("2026-12-20T00:00:00.000Z").unwrap();
        let index = TaskStitchIndex::from_jsonl(&format!(
            r#"{{"tid":77,"start_ns":{},"end_ns":{},"task_id":9,"label":"blocking_poll_task"}}"#,
            start_ns + 1_000_000,
            start_ns + 500_000_000,
        ))
        .unwrap();
        let thread_state = r#"<trace-query-result><node><schema name="thread-state"/>
<row><start-time id="1">1000000</start-time><thread id="2" fmt="tokio-rt-worker (0x4d) (app, pid: 10)"><tid id="3">77</tid><process id="4"><pid id="5">10</pid></process></thread><thread-state id="6">Blocked</thread-state><duration id="7">250000000</duration><process ref="4"/></row>
</node></trace-query-result>"#;
        let switch_sample = r#"<trace-query-result><node><schema name="context-switch-sample"/>
<row><event-time id="1">1000000</event-time><thread id="2"><tid id="3">77</tid><process id="4"><pid id="5">10</pid></process></thread><process ref="4"/><thread-state>Blocked</thread-state><tagged-backtrace id="6"><frame name="__semwait_signal"/><frame name="_RNvNtCsfQfHhyvAE2O_3std2rt19lang_start_internal"/><frame name="tokio::runtime::task::raw::poll"/><frame name="thread_start"/></tagged-backtrace></row>
</node></trace-query-result>"#;

        let (folded, stats) =
            stitch_xctrace_trace(start_ns, thread_state, switch_sample, &index, Some(10)).unwrap();
        assert_eq!(stats.matched_samples, 1);
        assert_eq!(stats.stitched_ns, 250_000_000);
        assert!(
            folded.contains(
                "tokio-rt-worker (tid:77);thread_start;tokio::runtime::task::raw::poll;[task] blocking_poll_task;std::rt::lang_start_internal;__semwait_signal 250000000"
            ),
            "unexpected folded output: {folded}"
        );

        // A short poll at the midpoint cannot own the entire 250 ms wait.
        let brief = TaskStitchIndex::from_jsonl(
            r#"{"tid":77,"start_ns":125900000,"end_ns":126100000,"task_id":3,"label":"brief"}"#,
        )
        .unwrap();
        let (plain, stats) =
            stitch_xctrace_trace(0, thread_state, switch_sample, &brief, Some(10)).unwrap();
        assert_eq!(stats.stitched_ns, 0);
        assert_eq!(plain, folded.replace(";[task] blocking_poll_task", ""));
    }
}
