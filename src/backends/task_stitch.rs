use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";
pub const STITCH_LOG_FILE: &str = "profile.raw.task-stitch.jsonl";
pub const STACKS_STITCHED_FOLDED: &str = "stacks.stitched.folded";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPollInterval {
    pub tid: u64,
    pub start_ns: u128,
    pub end_ns: u128,
    pub task_id: u64,
    pub label: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StitchStats {
    pub intervals_loaded: usize,
    pub total_blocked_ns: u64,
    pub stitched_ns: u64,
    pub matched_samples: usize,
}

type PollsByThread = HashMap<u64, Vec<(TaskPollInterval, Option<usize>)>>;

#[derive(Clone, Debug, Default)]
pub struct TaskStitchIndex {
    by_tid: PollsByThread,
    intervals_loaded: usize,
}

impl TaskStitchIndex {
    /// Loads poll intervals from a JSONL file emitted by `hotlap-tokio`.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the file cannot be read or contains malformed JSON lines.
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let mut bytes = std::fs::read(path)?;
        // A recorder deadline can kill the writer partway through a buffered
        // JSONL write. Keep the raw file and all complete records intact.
        if !bytes.ends_with(b"\n")
            && let Some(last) = bytes.iter().rposition(|&b| b == b'\n')
            && serde_json::from_slice::<TaskPollInterval>(&bytes[last + 1..])
                .is_err_and(|err| err.is_eof())
        {
            bytes.truncate(last + 1);
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        Self::from_jsonl(text)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }

    /// Parses JSONL poll interval records into a sorted per-TID lookup index.
    ///
    /// # Errors
    ///
    /// Returns an error if any non-empty line fails JSON deserialization.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, String> {
        let mut by_tid = PollsByThread::new();
        let mut count = 0usize;
        for (line_idx, raw) in jsonl.lines().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let interval: TaskPollInterval = serde_json::from_str(trimmed).map_err(|err| {
                format!("invalid task stitch JSON on line {}: {err}", line_idx + 1)
            })?;
            if interval.end_ns < interval.start_ns {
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
        Ok(Self {
            by_tid,
            intervals_loaded: count,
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
