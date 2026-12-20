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

#[derive(Clone, Debug, Default)]
pub struct TaskStitchIndex {
    by_tid: HashMap<u64, Vec<TaskPollInterval>>,
    intervals_loaded: usize,
}

impl TaskStitchIndex {
    /// Loads poll intervals from a JSONL file emitted by `hotlap-tokio`.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the file cannot be read or contains malformed JSON lines.
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_jsonl(&text)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }

    /// Parses JSONL poll interval records into a sorted per-TID lookup index.
    ///
    /// # Errors
    ///
    /// Returns an error if any non-empty line fails JSON deserialization.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, String> {
        let mut by_tid: HashMap<u64, Vec<TaskPollInterval>> = HashMap::new();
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
            by_tid.entry(interval.tid).or_default().push(interval);
            count += 1;
        }
        for list in by_tid.values_mut() {
            list.sort_by_key(|iv| (iv.start_ns, iv.end_ns));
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
        let pos = list.partition_point(|iv| iv.start_ns <= abs_unix_ns);
        if pos == 0 {
            return None;
        }
        let candidate = &list[pos - 1];
        (abs_unix_ns <= candidate.end_ns).then_some(candidate)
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

type SwitchSamplesByTid = HashMap<u64, Vec<(u64, Vec<String>)>>;

fn collect_switch_samples_by_tid(
    switch_sample_xml: &str,
    target_pid: Option<u32>,
) -> Result<SwitchSamplesByTid, String> {
    let sw_doc = roxmltree::Document::parse(switch_sample_xml)
        .map_err(|err| format!("invalid context-switch-sample XML: {err}"))?;
    let sw_ids = id_map(&sw_doc);
    let mut samples_by_tid: SwitchSamplesByTid = HashMap::new();
    for row in sw_doc.descendants().filter(|n| n.has_tag_name("row")) {
        if let Some(pid) = target_pid
            && row_pid(row, &sw_ids) != Some(pid)
        {
            continue;
        }
        let (Some(time_node), Some(thread_node), Some(bt_node)) = (
            row.children().find(|n| n.has_tag_name("event-time")),
            row.children().find(|n| n.has_tag_name("thread")),
            row.children().find(|n| n.has_tag_name("tagged-backtrace")),
        ) else {
            continue;
        };
        let (Some(tid), Some(t_ns)) = (
            node_tid(thread_node, &sw_ids),
            node_text(time_node, &sw_ids).and_then(|s| s.parse::<u64>().ok()),
        ) else {
            continue;
        };
        let bt_resolved = resolve_node(bt_node, &sw_ids);
        let mut frames: Vec<String> = bt_resolved
            .children()
            .filter(|n| n.has_tag_name("frame"))
            .filter_map(|f| resolve_node(f, &sw_ids).attribute("name"))
            .filter(|name| !name.is_empty())
            .map(|name| crate::parsers::xctrace::demangle_symbol(name).into_owned())
            .collect();
        if !frames.is_empty() {
            frames.reverse();
            samples_by_tid.entry(tid).or_default().push((t_ns, frames));
        }
    }
    for list in samples_by_tid.values_mut() {
        list.sort_by_key(|(t, _)| *t);
    }
    Ok(samples_by_tid)
}

/// Stitches `hotlap-tokio` poll intervals into `xctrace` System Trace `Blocked` intervals,
/// demangling Rust and C++ symbols in-process with `addr2line::demangle_auto`.
///
/// # Errors
///
/// Returns an error if either XML export cannot be parsed.
pub fn stitch_xctrace_trace(
    trace_start_unix_ns: u128,
    thread_state_xml: &str,
    switch_sample_xml: &str,
    index: &TaskStitchIndex,
    target_pid: Option<u32>,
) -> Result<(String, StitchStats), String> {
    let samples_by_tid = collect_switch_samples_by_tid(switch_sample_xml, target_pid)?;

    let ts_doc = roxmltree::Document::parse(thread_state_xml)
        .map_err(|err| format!("invalid thread-state XML: {err}"))?;
    let ts_ids = id_map(&ts_doc);
    let mut folded: BTreeMap<String, u64> = BTreeMap::new();
    let mut stats = StitchStats {
        intervals_loaded: index.intervals_loaded(),
        ..StitchStats::default()
    };

    for row in ts_doc.descendants().filter(|n| n.has_tag_name("row")) {
        if let Some(pid) = target_pid
            && row_pid(row, &ts_ids) != Some(pid)
        {
            continue;
        }
        let (Some(time_node), Some(dur_node), Some(thread_node), Some(state_node)) = (
            row.children().find(|n| n.has_tag_name("start-time")),
            row.children().find(|n| n.has_tag_name("duration")),
            row.children().find(|n| n.has_tag_name("thread")),
            row.children().find(|n| n.has_tag_name("thread-state")),
        ) else {
            continue;
        };
        if node_text(state_node, &ts_ids) != Some("Blocked") {
            continue;
        }
        let (Some(tid), Some(rel_start), Some(dur)) = (
            node_tid(thread_node, &ts_ids),
            node_text(time_node, &ts_ids).and_then(|s| s.parse::<u64>().ok()),
            node_text(dur_node, &ts_ids).and_then(|s| s.parse::<u64>().ok()),
        ) else {
            continue;
        };
        if dur == 0 || (rel_start == 0 && dur > 100_000_000) {
            continue;
        }
        let thread_name = node_thread_name(thread_node, &ts_ids);
        let thread_label = format!("{thread_name} (tid:{tid})");
        let abs_mid = trace_start_unix_ns
            .saturating_add(u128::from(rel_start))
            .saturating_add(u128::from(dur / 2));
        let base_frames = nearest_frames(&samples_by_tid, tid, rel_start)
            .cloned()
            .unwrap_or_else(|| vec!["[no_sample]".to_owned()]);
        let stack_frames = if let Some(interval) = index.find(tid, abs_mid) {
            stats.stitched_ns = stats.stitched_ns.saturating_add(dur);
            stats.matched_samples += 1;
            inject_task_frame(&base_frames, &interval.label)
        } else {
            base_frames
        };
        stats.total_blocked_ns = stats.total_blocked_ns.saturating_add(dur);

        let mut escaped = Vec::with_capacity(stack_frames.len() + 1);
        escaped.push(crate::folded::escape_frame(&thread_label));
        for frame in &stack_frames {
            escaped.push(crate::folded::escape_frame(frame));
        }
        let key = escaped.join(";");
        *folded.entry(key).or_default() += dur;
    }

    let mut out = String::new();
    for (stack, weight) in folded {
        use std::fmt::Write as _;
        let _ = writeln!(out, "{stack} {weight}");
    }
    Ok((out, stats))
}

fn id_map<'a, 'input>(
    doc: &'a roxmltree::Document<'input>,
) -> BTreeMap<&'a str, roxmltree::Node<'a, 'input>> {
    doc.descendants()
        .filter_map(|n| n.attribute("id").map(|id| (id, n)))
        .collect()
}

fn resolve_node<'a, 'input>(
    mut node: roxmltree::Node<'a, 'input>,
    ids: &BTreeMap<&'a str, roxmltree::Node<'a, 'input>>,
) -> roxmltree::Node<'a, 'input> {
    for _ in 0..8 {
        if let Some(r) = node.attribute("ref")
            && let Some(target) = ids.get(r)
        {
            node = *target;
            continue;
        }
        break;
    }
    node
}

fn node_text<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    ids: &BTreeMap<&'a str, roxmltree::Node<'a, 'input>>,
) -> Option<&'a str> {
    resolve_node(node, ids).text().map(str::trim)
}

fn node_tid<'a, 'input>(
    thread_node: roxmltree::Node<'a, 'input>,
    ids: &BTreeMap<&'a str, roxmltree::Node<'a, 'input>>,
) -> Option<u64> {
    let resolved = resolve_node(thread_node, ids);
    let tid_node = resolved.children().find(|n| n.has_tag_name("tid"))?;
    node_text(tid_node, ids)?.parse::<u64>().ok()
}

fn node_thread_name<'a, 'input>(
    thread_node: roxmltree::Node<'a, 'input>,
    ids: &BTreeMap<&'a str, roxmltree::Node<'a, 'input>>,
) -> String {
    let resolved = resolve_node(thread_node, ids);
    resolved
        .attribute("fmt")
        .and_then(|fmt| fmt.split(" (").next())
        .filter(|name| !name.is_empty())
        .unwrap_or("thread")
        .to_owned()
}

fn row_pid<'a, 'input>(
    row: roxmltree::Node<'a, 'input>,
    ids: &BTreeMap<&'a str, roxmltree::Node<'a, 'input>>,
) -> Option<u32> {
    let proc_node = row.children().find(|n| n.has_tag_name("process"))?;
    let resolved = resolve_node(proc_node, ids);
    let pid_node = resolved.children().find(|n| n.has_tag_name("pid"))?;
    node_text(pid_node, ids)?.parse::<u32>().ok()
}

fn nearest_frames(
    samples_by_tid: &SwitchSamplesByTid,
    tid: u64,
    rel_ns: u64,
) -> Option<&Vec<String>> {
    let list = samples_by_tid.get(&tid)?;
    let pos = list.partition_point(|(t, _)| *t < rel_ns);
    let mut best: Option<(u64, &Vec<String>)> = None;
    for idx in [pos.saturating_sub(1), pos] {
        if let Some((t, frames)) = list.get(idx) {
            let diff = t.abs_diff(rel_ns);
            if diff <= 50_000_000 && best.is_none_or(|(d, _)| diff < d) {
                best = Some((diff, frames));
            }
        }
    }
    best.map(|(_, frames)| frames)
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
<row><event-time id="1">1000000</event-time><thread id="2"><tid id="3">77</tid><process id="4"><pid id="5">10</pid></process></thread><process ref="4"/><tagged-backtrace id="6"><frame name="__semwait_signal"/><frame name="_RNvNtCsfQfHhyvAE2O_3std2rt19lang_start_internal"/><frame name="tokio::runtime::task::raw::poll"/><frame name="thread_start"/></tagged-backtrace></row>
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
    }
}
