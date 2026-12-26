use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct XctraceCpuProfile {
    pub rows: Vec<XctraceCpuRow>,
    pub total_weight: f64,
    pub weight_unit: XctraceWeightUnit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum XctraceWeightUnit {
    Nanoseconds,
    Cycles,
}

impl XctraceWeightUnit {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Nanoseconds => "nanoseconds",
            Self::Cycles => "cycles",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct XctraceCpuRow {
    pub symbol: String,
    pub weight: f64,
}

/// Parses exported CPU samples, returning an empty profile on error.
///
/// Prefer [`parse_cpu_profile_for_pid`] when callers need explicit parse errors.
#[must_use]
pub fn parse_cpu_profile(xml: &str) -> XctraceCpuProfile {
    parse_cpu_profile_for_pid(xml, None).unwrap_or(XctraceCpuProfile {
        rows: Vec::new(),
        total_weight: 0.0,
        weight_unit: XctraceWeightUnit::Nanoseconds,
    })
}

/// Parses exported CPU samples, resolving xctrace's id/ref cells.
/// Weights retain the export's raw units: time-profile uses ns, cpu-profile cycles.
/// Simplified legacy rows with a `weight` cell are interpreted as nanoseconds.
///
/// # Errors
/// Returns an error for invalid XML, broken references, mixed weight units,
/// or no usable target rows.
pub fn parse_cpu_profile_for_pid(
    xml: &str,
    target_pid: Option<u32>,
) -> Result<XctraceCpuProfile, String> {
    visit_cpu_profile(xml, target_pid, |_, _, _| Ok(()))
}

pub(crate) fn visit_cpu_profile(
    xml: &str,
    target_pid: Option<u32>,
    mut sample: impl FnMut(&[&str], &str, SampleLocation) -> Result<(), String>,
) -> Result<XctraceCpuProfile, String> {
    let document =
        roxmltree::Document::parse(xml).map_err(|error| format!("invalid xctrace XML: {error}"))?;
    let ids = document
        .descendants()
        .filter_map(|node| node.attribute("id").map(|id| (id, node)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut rows = Vec::new();
    let mut weight_unit = None;
    for row in document
        .descendants()
        .filter(|node| node.has_tag_name("row"))
    {
        if let Some(pid) = target_pid {
            let process = row
                .children()
                .find(|node| node.has_tag_name("process"))
                .or_else(|| row.children().find(|node| node.has_tag_name("thread")));
            let Some(process) = process else {
                continue;
            };
            if node_pid(process, &ids, 0)? != Some(pid) {
                continue;
            }
        }
        let mut weight_cells = row
            .children()
            .filter(|node| node.has_tag_name("weight") || node.has_tag_name("cycle-weight"));
        let Some(weight) = weight_cells.next() else {
            continue;
        };
        let row_unit = if weight.has_tag_name("cycle-weight") {
            XctraceWeightUnit::Cycles
        } else {
            XctraceWeightUnit::Nanoseconds
        };
        let raw = resolve_cell(weight, &ids)?
            .text()
            .unwrap_or_default()
            .trim();
        let weight_value = raw.parse::<f64>().ok();
        let Some(weight_value) = weight_value.filter(|value| value.is_finite() && *value >= 0.0)
        else {
            continue;
        };
        if weight_unit.is_some_and(|unit| unit != row_unit)
            || weight_cells.any(|cell| cell.tag_name() != weight.tag_name())
        {
            return Err("mixed xctrace weight units (nanoseconds and cycles)".to_string());
        }
        weight_unit = Some(row_unit);
        let weight = weight_value;
        let mut location = sample_location(row, &ids)?;
        let mut frames = Vec::new();
        if let Some(symbol) = row.children().find(|node| node.has_tag_name("symbol")) {
            frames.extend(
                resolve_cell(symbol, &ids)?
                    .text()
                    .map(str::trim)
                    .filter(|text| !text.is_empty()),
            );
        } else if let Some(stack) = row
            .children()
            .find(|node| node.has_tag_name("backtrace") || node.has_tag_name("tagged-backtrace"))
        {
            location.beam_image = collect_frames(stack, &ids, 0, &mut frames)?;
        }
        sample(&frames, raw, location)?;
        if let Some(&symbol) = frames.first() {
            rows.push(XctraceCpuRow {
                symbol: symbol.to_owned(),
                weight,
            });
        }
    }
    if rows.is_empty() {
        return Err(
            "xctrace export has no usable CPU samples for the requested process".to_string(),
        );
    }
    let total_weight: f64 = rows.iter().map(|row| row.weight).sum();
    if !total_weight.is_finite() {
        return Err("xctrace total weight is not finite".to_string());
    }
    Ok(XctraceCpuProfile {
        rows,
        total_weight,
        weight_unit: weight_unit.unwrap_or(XctraceWeightUnit::Nanoseconds),
    })
}

type CellIds<'a, 'input> = std::collections::BTreeMap<&'input str, roxmltree::Node<'a, 'input>>;

fn resolve_cell<'a, 'input>(
    mut node: roxmltree::Node<'a, 'input>,
    ids: &CellIds<'a, 'input>,
) -> Result<roxmltree::Node<'a, 'input>, String> {
    for _ in 0..32 {
        let Some(reference) = node.attribute("ref") else {
            return Ok(node);
        };
        node = *ids
            .get(reference)
            .ok_or_else(|| format!("missing xctrace reference {reference}"))?;
    }
    Err("cyclic xctrace reference".to_string())
}

fn node_pid<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    ids: &CellIds<'a, 'input>,
    depth: usize,
) -> Result<Option<u32>, String> {
    if depth >= 32 {
        return Err("cyclic or deeply nested xctrace process".to_string());
    }
    let node = resolve_cell(node, ids)?;
    if let Some(pid) = node.attribute("pid").and_then(|value| value.parse().ok()) {
        return Ok(Some(pid));
    }
    for child in node.children().filter(roxmltree::Node::is_element) {
        if child.has_tag_name("pid") {
            return Ok(resolve_cell(child, ids)?
                .text()
                .and_then(|text| text.trim().parse().ok()));
        }
        if child.has_tag_name("process") {
            return node_pid(child, ids, depth + 1);
        }
    }
    Ok(None)
}

fn collect_frames<'a, 'input>(
    stack: roxmltree::Node<'a, 'input>,
    ids: &CellIds<'a, 'input>,
    depth: usize,
    frames: &mut Vec<&'a str>,
) -> Result<bool, String> {
    let mut beam_image = false;
    if depth >= 32 {
        return Err("cyclic or deeply nested xctrace backtrace".to_string());
    }
    let stack = resolve_cell(stack, ids)?;
    for child in stack.children().filter(roxmltree::Node::is_element) {
        let child = resolve_cell(child, ids)?;
        if child.has_tag_name("frame") {
            if !beam_image {
                beam_image = child
                    .children()
                    .filter(|n| n.has_tag_name("binary"))
                    .filter_map(|n| resolve_cell(n, ids).ok())
                    .filter_map(|n| n.attribute("path").or_else(|| n.attribute("name")))
                    .any(crate::beam::detect::is_beam_image);
            }
            frames.extend(
                child
                    .attribute("name")
                    .or_else(|| child.text())
                    .or_else(|| child.attribute("addr"))
                    .map(str::trim)
                    .filter(|name| !name.is_empty()),
            );
        } else if child.has_tag_name("backtrace") {
            beam_image |= collect_frames(child, ids, depth + 1, frames)?;
        }
    }
    Ok(beam_image)
}

#[must_use]
pub fn render_cpu_profile_summary_text(profile: &XctraceCpuProfile) -> String {
    let mut summary = format!(
        "xctrace rows: {}\nxctrace weight unit: {}\nxctrace total weight: {:.6}\n",
        profile.rows.len(),
        profile.weight_unit.as_str(),
        profile.total_weight
    );
    for row in &profile.rows {
        let _ = writeln!(summary, "{}: {:.6}", row.symbol, row.weight);
    }
    summary
}

fn cell<'a, 'input>(
    row: roxmltree::Node<'a, 'input>,
    ids: &CellIds<'a, 'input>,
    name: &str,
) -> Result<roxmltree::Node<'a, 'input>, String> {
    let node = row
        .children()
        .find(|n| n.has_tag_name(name))
        .ok_or_else(|| format!("missing xctrace {name}"))?;
    resolve_cell(node, ids)
}

fn number(row: roxmltree::Node<'_, '_>, ids: &CellIds<'_, '_>, name: &str) -> Result<u64, String> {
    cell(row, ids, name)?
        .text()
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| format!("invalid xctrace {name}"))
}

fn visit_intervals(
    xml: &str,
    pid: u32,
    mut visit: impl FnMut(roxmltree::Node<'_, '_>, &CellIds<'_, '_>, u64) -> Result<(), String>,
) -> Result<(), String> {
    let doc =
        roxmltree::Document::parse(xml).map_err(|err| format!("invalid xctrace XML: {err}"))?;
    let ids = doc
        .descendants()
        .filter_map(|n| n.attribute("id").map(|id| (id, n)))
        .collect();
    for row in doc.descendants().filter(|n| n.has_tag_name("row")) {
        let process = cell(row, &ids, "process")?;
        if node_pid(process, &ids, 0)? == Some(pid) {
            visit(row, &ids, number(row, &ids, "duration")?)?;
        }
    }
    Ok(())
}

pub(crate) fn parse_syscalls(
    xml: &str,
    pid: u32,
) -> Result<(super::strace::StraceSummary, u64), String> {
    let mut result = super::strace::StraceSummary {
        total_calls: 0,
        total_seconds: 0.0,
        by_syscall: std::collections::BTreeMap::new(),
    };
    let mut total_duration_ns = 0_u64;
    visit_intervals(xml, pid, |row, ids, ns| {
        let call = cell(row, ids, "syscall")?;
        let name = call
            .attribute("fmt")
            .or_else(|| call.text())
            .filter(|s| !s.trim().is_empty())
            .ok_or("missing xctrace syscall name")?;
        total_duration_ns = total_duration_ns
            .checked_add(ns)
            .ok_or("xctrace syscall duration overflow")?;
        result.add_call(
            Some(name),
            std::time::Duration::from_nanos(ns).as_secs_f64(),
        );
        Ok(())
    })?;
    if result.total_calls == 0 {
        return Err("no xctrace syscall intervals for target PID".into());
    }
    Ok((result, total_duration_ns))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ThreadTimes {
    pub tid: u64,
    pub blocked_ns: u64,
    pub runnable_ns: u64,
    pub preempted_ns: u64,
    pub running_ns: u64,
    pub interrupted_ns: u64,
    pub raw_blocked_ns: u64,
    pub excluded_zero_origin_blocked_ns: u64,
    pub terminal_blocked_ns: u64,
    pub capture_end_blocked_ns: u64,
    pub wake_delay_runnable_ns: u64,
    pub idle_ns: u64,
    pub unknown_ns: u64,
    pub terminated_ns: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct IntervalTotal {
    pub ns: u64,
    pub intervals: usize,
    pub reason: &'static str,
}

impl IntervalTotal {
    fn new(reason: &'static str) -> Self {
        Self {
            ns: 0,
            intervals: 0,
            reason,
        }
    }

    fn add(&mut self, ns: u64, context: &str) -> Result<(), String> {
        self.ns = self.ns.checked_add(ns).ok_or_else(|| context.to_string())?;
        self.intervals += 1;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BlockedBoundarySummary {
    pub unit: &'static str,
    pub raw_blocked: IntervalTotal,
    pub excluded_zero_origin_blocked: IntervalTotal,
    pub excluded_idle: IntervalTotal,
    pub excluded_unknown: IntervalTotal,
    pub excluded_terminated: IntervalTotal,
    pub charged_blocked: IntervalTotal,
    pub unresumed_blocked: IntervalTotal,
    pub terminal_blocked: IntervalTotal,
    pub capture_end_blocked: IntervalTotal,
    pub runnable: IntervalTotal,
    pub wake_delay_runnable: IntervalTotal,
    pub preempted_ns: u64,
    pub running_ns: u64,
    pub interrupted_ns: u64,
    pub summed_thread_blocked_ns: u64,
    pub wall_blocked_union_ns: u64,
    pub blocked_concurrency_overlap_ns: u64,
    pub trace_window_ns: u64,
    /// Elapsed span of observed thread activity, including waits and startup
    /// after launch suspension. This can extend beyond time spent in `main()`.
    pub active_span_ns: u64,
}

impl Default for BlockedBoundarySummary {
    fn default() -> Self {
        Self {
            unit: "nanoseconds",
            raw_blocked: IntervalTotal::new("all_target_blocked_intervals"),
            excluded_zero_origin_blocked: IntervalTotal::new("zero_origin_launch_suspension"),
            excluded_idle: IntervalTotal::new("idle_thread_state"),
            excluded_unknown: IntervalTotal::new("unobserved_thread_state"),
            excluded_terminated: IntervalTotal::new("post_exit_terminated"),
            charged_blocked: IntervalTotal::new("post_origin_blocked_intervals"),
            unresumed_blocked: IntervalTotal::new("blocked_without_observed_resume"),
            terminal_blocked: IntervalTotal::new("blocked_followed_by_terminated"),
            capture_end_blocked: IntervalTotal::new("blocked_at_capture_end"),
            runnable: IntervalTotal::new("all_target_runnable_intervals"),
            wake_delay_runnable: IntervalTotal::new("runnable_after_post_origin_blocked"),
            preempted_ns: 0,
            running_ns: 0,
            interrupted_ns: 0,
            summed_thread_blocked_ns: 0,
            wall_blocked_union_ns: 0,
            blocked_concurrency_overlap_ns: 0,
            trace_window_ns: 0,
            active_span_ns: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BlockedStackEntry {
    pub stack: String,
    pub weight_ns: u64,
    pub intervals: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BlockedStackReport {
    pub unit: &'static str,
    pub frame_scope: &'static str,
    pub frame_scope_note: &'static str,
    pub attributed_ns: u64,
    pub attributed_intervals: usize,
    pub unattributed_ns: u64,
    pub unattributed_intervals: usize,
    pub unmatched_no_sample: IntervalTotal,
    pub unmatched_missing_stack: IntervalTotal,
    pub conflicting_state: IntervalTotal,
    pub conflicting_stack: IntervalTotal,
    pub duplicate_switch_out_collisions: usize,
    pub folded_total_ns: u64,
    pub stacks: Vec<BlockedStackEntry>,
    #[serde(skip)]
    pub folded: String,
}

impl Default for BlockedStackReport {
    fn default() -> Self {
        Self {
            unit: "nanoseconds",
            frame_scope: "user",
            frame_scope_note: "System Trace context-switch-sample captures user-space switch-out frames only; kernel frames are not included.",
            attributed_ns: 0,
            attributed_intervals: 0,
            unattributed_ns: 0,
            unattributed_intervals: 0,
            unmatched_no_sample: IntervalTotal::new("no_matching_switch_out_sample"),
            unmatched_missing_stack: IntervalTotal::new("switch_out_sample_missing_stack"),
            conflicting_state: IntervalTotal::new("switch_out_state_not_blocked_or_ambiguous"),
            conflicting_stack: IntervalTotal::new(
                "conflicting_switch_out_stacks_at_same_timestamp",
            ),
            duplicate_switch_out_collisions: 0,
            folded_total_ns: 0,
            stacks: Vec::new(),
            folded: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThreadStates {
    pub target_pid: u32,
    pub weight_unit: &'static str,
    pub total_blocked_ns: u64,
    pub boundaries: BlockedBoundarySummary,
    pub threads: Vec<ThreadTimes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_stacks: Option<BlockedStackReport>,
}

impl ThreadStates {
    #[must_use]
    pub fn text(&self) -> String {
        let b = &self.boundaries;
        let mut text = format!(
            "pid {} blocked: {} ns\n\
             raw blocked: {} ns ({} intervals)\n\
             excluded zero-origin launch suspension: {} ns ({} intervals; {})\n\
             excluded idle: {} ns ({} intervals; {})\n\
             excluded unknown: {} ns ({} intervals; {})\n\
             excluded terminated: {} ns ({} intervals; {})\n\
             charged blocked (summed across threads): {} ns ({} intervals)\n\
             wall blocked union: {} ns (overlap: {} ns)\n\
             unresumed blocked: {} ns ({} intervals; terminal={} ns / {}, capture-end={} ns / {})\n\
             runnable: {} ns ({} intervals; wake delay after blocked: {} ns / {})\n\
             trace window: {} ns; active span: {} ns (first to last observed activity, including waits and startup)\n",
            self.target_pid,
            self.total_blocked_ns,
            b.raw_blocked.ns,
            b.raw_blocked.intervals,
            b.excluded_zero_origin_blocked.ns,
            b.excluded_zero_origin_blocked.intervals,
            b.excluded_zero_origin_blocked.reason,
            b.excluded_idle.ns,
            b.excluded_idle.intervals,
            b.excluded_idle.reason,
            b.excluded_unknown.ns,
            b.excluded_unknown.intervals,
            b.excluded_unknown.reason,
            b.excluded_terminated.ns,
            b.excluded_terminated.intervals,
            b.excluded_terminated.reason,
            b.charged_blocked.ns,
            b.charged_blocked.intervals,
            b.wall_blocked_union_ns,
            b.blocked_concurrency_overlap_ns,
            b.unresumed_blocked.ns,
            b.unresumed_blocked.intervals,
            b.terminal_blocked.ns,
            b.terminal_blocked.intervals,
            b.capture_end_blocked.ns,
            b.capture_end_blocked.intervals,
            b.runnable.ns,
            b.runnable.intervals,
            b.wake_delay_runnable.ns,
            b.wake_delay_runnable.intervals,
            b.trace_window_ns,
            b.active_span_ns,
        );
        if let Some(report) = &self.blocked_stacks {
            let _ = writeln!(
                text,
                "frame scope: {} ({})\n\
                 attributed blocked: {} ns ({} intervals)\n\
                 unattributed blocked: {} ns ({} intervals; no-sample={} ns, missing-stack={} ns, state-conflict={} ns, stack-conflict={} ns)",
                report.frame_scope,
                report.frame_scope_note,
                report.attributed_ns,
                report.attributed_intervals,
                report.unattributed_ns,
                report.unattributed_intervals,
                report.unmatched_no_sample.ns,
                report.unmatched_missing_stack.ns,
                report.conflicting_state.ns,
                report.conflicting_stack.ns,
            );
            for entry in report.stacks.iter().take(20) {
                let _ = writeln!(
                    text,
                    "{} ns ({} intervals)  {}",
                    entry.weight_ns, entry.intervals, entry.stack
                );
            }
        }
        for t in &self.threads {
            let _ = writeln!(
                text,
                "tid {} blocked={} runnable={} preempted={} running={} interrupted={} raw_blocked={} zero_origin={} terminal={} capture_end={} wake_delay={} idle={} unknown={} terminated={} ns",
                t.tid,
                t.blocked_ns,
                t.runnable_ns,
                t.preempted_ns,
                t.running_ns,
                t.interrupted_ns,
                t.raw_blocked_ns,
                t.excluded_zero_origin_blocked_ns,
                t.terminal_blocked_ns,
                t.capture_end_blocked_ns,
                t.wake_delay_runnable_ns,
                t.idle_ns,
                t.unknown_ns,
                t.terminated_ns,
            );
        }
        text
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ThreadIntervalState {
    Blocked,
    Runnable,
    Preempted,
    Running,
    Interrupted,
    Idle,
    Unknown,
    Terminated,
}

struct ThreadInterval {
    start_ns: u64,
    duration_ns: u64,
    end_ns: u64,
    seq: usize,
    state: ThreadIntervalState,
}

pub(crate) struct ChargedBlockedInterval {
    pub(crate) tid: u64,
    pub(crate) start_ns: u64,
    pub(crate) duration_ns: u64,
}

fn add_ns(target: &mut u64, delta: u64, context: &str) -> Result<(), String> {
    *target = target
        .checked_add(delta)
        .ok_or_else(|| context.to_string())?;
    Ok(())
}

type ThreadNames = std::collections::BTreeMap<u64, String>;

fn collect_thread_timelines(
    names: &mut ThreadNames,
    xml: &str,
    pid: u32,
) -> Result<std::collections::BTreeMap<u64, Vec<ThreadInterval>>, String> {
    let mut timelines = std::collections::BTreeMap::<u64, Vec<ThreadInterval>>::new();
    let mut seq = 0_usize;
    visit_intervals(xml, pid, |row, ids, duration_ns| {
        let state_text = cell(row, ids, "thread-state")?
            .text()
            .ok_or("missing thread state")?;
        let state = match state_text {
            "Blocked" => ThreadIntervalState::Blocked,
            "Runnable" => ThreadIntervalState::Runnable,
            "Preempted" => ThreadIntervalState::Preempted,
            "Running" => ThreadIntervalState::Running,
            "Interrupted" => ThreadIntervalState::Interrupted,
            "Idle" => ThreadIntervalState::Idle,
            "Unknown" => ThreadIntervalState::Unknown,
            "Terminated" => ThreadIntervalState::Terminated,
            _ => return Err(format!("unsupported xctrace thread state {state_text}")),
        };
        let thread_node = cell(row, ids, "thread")?;
        if let Some(thread_pid) = node_pid(thread_node, ids, 0)?
            && thread_pid != pid
        {
            return Err(format!(
                "mismatched xctrace thread process pid {thread_pid} for target {pid}"
            ));
        }
        let tid = number(thread_node, ids, "tid")?;
        names.entry(tid).or_insert_with(|| {
            thread_node
                .attribute("fmt")
                .and_then(|fmt| fmt.split(" (").next())
                .filter(|name| !name.is_empty())
                .unwrap_or("thread")
                .to_owned()
        });
        let start_ns = number(row, ids, "start-time")?;
        let end_ns = start_ns
            .checked_add(duration_ns)
            .ok_or("xctrace interval end time overflow")?;
        timelines.entry(tid).or_default().push(ThreadInterval {
            start_ns,
            duration_ns,
            end_ns,
            seq,
            state,
        });
        seq += 1;
        Ok(())
    })?;
    if timelines.is_empty() {
        return Err("no xctrace thread states for target PID".into());
    }
    Ok(timelines)
}

fn record_blocked_interval(
    item: &ThreadInterval,
    next: Option<&ThreadInterval>,
    thread: &mut ThreadTimes,
    boundaries: &mut BlockedBoundarySummary,
    charged_intervals: &mut Vec<ChargedBlockedInterval>,
    blocked_spans: &mut Vec<(u64, u64)>,
) -> Result<(), String> {
    boundaries
        .raw_blocked
        .add(item.duration_ns, "xctrace blocked time overflow")?;
    add_ns(
        &mut thread.raw_blocked_ns,
        item.duration_ns,
        "xctrace thread time overflow",
    )?;
    if item.start_ns == 0 {
        boundaries
            .excluded_zero_origin_blocked
            .add(item.duration_ns, "xctrace excluded blocked time overflow")?;
        return add_ns(
            &mut thread.excluded_zero_origin_blocked_ns,
            item.duration_ns,
            "xctrace thread time overflow",
        );
    }
    boundaries
        .charged_blocked
        .add(item.duration_ns, "xctrace charged blocked time overflow")?;
    add_ns(
        &mut thread.blocked_ns,
        item.duration_ns,
        "xctrace thread time overflow",
    )?;
    charged_intervals.push(ChargedBlockedInterval {
        tid: thread.tid,
        start_ns: item.start_ns,
        duration_ns: item.duration_ns,
    });
    blocked_spans.push((item.start_ns, item.end_ns));
    match next {
        Some(n) if n.state == ThreadIntervalState::Terminated => {
            boundaries
                .terminal_blocked
                .add(item.duration_ns, "xctrace terminal blocked time overflow")?;
            boundaries
                .unresumed_blocked
                .add(item.duration_ns, "xctrace unresumed blocked time overflow")?;
            add_ns(
                &mut thread.terminal_blocked_ns,
                item.duration_ns,
                "xctrace thread time overflow",
            )
        }
        None => {
            boundaries.capture_end_blocked.add(
                item.duration_ns,
                "xctrace capture-end blocked time overflow",
            )?;
            boundaries
                .unresumed_blocked
                .add(item.duration_ns, "xctrace unresumed blocked time overflow")?;
            add_ns(
                &mut thread.capture_end_blocked_ns,
                item.duration_ns,
                "xctrace thread time overflow",
            )
        }
        Some(n) if n.state == ThreadIntervalState::Runnable => {
            boundaries
                .wake_delay_runnable
                .add(n.duration_ns, "xctrace wake delay overflow")?;
            add_ns(
                &mut thread.wake_delay_runnable_ns,
                n.duration_ns,
                "xctrace thread time overflow",
            )
        }
        Some(_) => Ok(()),
    }
}

fn record_other_state(
    item: &ThreadInterval,
    thread: &mut ThreadTimes,
    boundaries: &mut BlockedBoundarySummary,
) -> Result<(), String> {
    let ns = item.duration_ns;
    match item.state {
        ThreadIntervalState::Blocked => unreachable!("blocked intervals handled separately"),
        ThreadIntervalState::Runnable => {
            boundaries
                .runnable
                .add(ns, "xctrace runnable time overflow")?;
            add_ns(&mut thread.runnable_ns, ns, "xctrace thread time overflow")
        }
        ThreadIntervalState::Preempted => {
            add_ns(
                &mut boundaries.preempted_ns,
                ns,
                "xctrace preempted time overflow",
            )?;
            add_ns(&mut thread.preempted_ns, ns, "xctrace thread time overflow")
        }
        ThreadIntervalState::Running => {
            add_ns(
                &mut boundaries.running_ns,
                ns,
                "xctrace running time overflow",
            )?;
            add_ns(&mut thread.running_ns, ns, "xctrace thread time overflow")
        }
        ThreadIntervalState::Interrupted => {
            add_ns(
                &mut boundaries.interrupted_ns,
                ns,
                "xctrace interrupted time overflow",
            )?;
            add_ns(
                &mut thread.interrupted_ns,
                ns,
                "xctrace thread time overflow",
            )
        }
        ThreadIntervalState::Idle => {
            boundaries
                .excluded_idle
                .add(ns, "xctrace idle time overflow")?;
            add_ns(&mut thread.idle_ns, ns, "xctrace thread time overflow")
        }
        ThreadIntervalState::Unknown => {
            boundaries
                .excluded_unknown
                .add(ns, "xctrace unknown time overflow")?;
            add_ns(&mut thread.unknown_ns, ns, "xctrace thread time overflow")
        }
        ThreadIntervalState::Terminated => {
            boundaries
                .excluded_terminated
                .add(ns, "xctrace terminated time overflow")?;
            add_ns(
                &mut thread.terminated_ns,
                ns,
                "xctrace thread time overflow",
            )
        }
    }
}

fn parse_thread_states_inner(
    names: &mut ThreadNames,
    xml: &str,
    pid: u32,
) -> Result<(ThreadStates, Vec<ChargedBlockedInterval>), String> {
    let timelines = collect_thread_timelines(names, xml, pid)?;
    let mut threads = Vec::with_capacity(timelines.len());
    let mut boundaries = BlockedBoundarySummary::default();
    let mut charged_intervals = Vec::new();
    let mut blocked_spans = Vec::<(u64, u64)>::new();
    let mut min_start = u64::MAX;
    let mut max_end = 0_u64;
    let mut first_active = u64::MAX;
    let mut last_active = 0_u64;

    for (tid, mut intervals) in timelines {
        intervals.sort_by_key(|item| (item.start_ns, item.duration_ns, item.seq));
        let mut thread = ThreadTimes {
            tid,
            ..Default::default()
        };
        for (index, item) in intervals.iter().enumerate() {
            min_start = min_start.min(item.start_ns);
            max_end = max_end.max(item.end_ns);
            // Trace padding before a thread starts or after it exits is not
            // part of the observed target lifetime.
            let active = match item.state {
                ThreadIntervalState::Idle
                | ThreadIntervalState::Unknown
                | ThreadIntervalState::Terminated => false,
                ThreadIntervalState::Blocked => item.start_ns != 0,
                _ => true,
            };
            if active {
                first_active = first_active.min(item.start_ns);
                last_active = last_active.max(item.end_ns);
            }
            if item.state == ThreadIntervalState::Blocked {
                record_blocked_interval(
                    item,
                    intervals.get(index + 1),
                    &mut thread,
                    &mut boundaries,
                    &mut charged_intervals,
                    &mut blocked_spans,
                )?;
            } else {
                record_other_state(item, &mut thread, &mut boundaries)?;
            }
        }
        threads.push(thread);
    }

    boundaries.summed_thread_blocked_ns = boundaries.charged_blocked.ns;
    boundaries.wall_blocked_union_ns = merged_span_ns(&mut blocked_spans)?;
    boundaries.blocked_concurrency_overlap_ns = boundaries
        .summed_thread_blocked_ns
        .saturating_sub(boundaries.wall_blocked_union_ns);
    boundaries.trace_window_ns = max_end.saturating_sub(min_start);
    boundaries.active_span_ns = last_active.saturating_sub(first_active);

    Ok((
        ThreadStates {
            target_pid: pid,
            weight_unit: "nanoseconds",
            total_blocked_ns: boundaries.charged_blocked.ns,
            boundaries,
            threads,
            blocked_stacks: None,
        },
        charged_intervals,
    ))
}

fn merged_span_ns(spans: &mut [(u64, u64)]) -> Result<u64, String> {
    if spans.is_empty() {
        return Ok(0);
    }
    spans.sort_unstable();
    let mut total = 0_u64;
    let (mut cur_start, mut cur_end) = spans[0];
    for &(start, end) in &spans[1..] {
        if start <= cur_end {
            cur_end = cur_end.max(end);
        } else {
            total = total
                .checked_add(cur_end.saturating_sub(cur_start))
                .ok_or("xctrace union span overflow")?;
            cur_start = start;
            cur_end = end;
        }
    }
    total
        .checked_add(cur_end.saturating_sub(cur_start))
        .ok_or_else(|| "xctrace union span overflow".to_string())
}

/// Parses System Trace `thread-state` XML and reconciles raw, excluded,
/// unresumed, runnable, and charged blocked boundaries for `pid`.
///
/// # Errors
/// Returns an error for invalid XML, broken references, mismatched process/thread
/// PIDs, unsupported thread states, arithmetic overflow, or no target rows.
pub fn parse_thread_states(xml: &str, pid: u32) -> Result<ThreadStates, String> {
    let (states, _) = parse_thread_states_inner(&mut ThreadNames::new(), xml, pid)?;
    Ok(states)
}

struct SwitchOutSample {
    state: Option<String>,
    stack: Option<String>,
}

fn optional_cell<'a, 'input>(
    row: roxmltree::Node<'a, 'input>,
    ids: &CellIds<'a, 'input>,
    name: &str,
) -> Result<Option<roxmltree::Node<'a, 'input>>, String> {
    let Some(node) = row.children().find(|n| n.has_tag_name(name)) else {
        return Ok(None);
    };
    let resolved = resolve_cell(node, ids)?;
    if resolved.has_tag_name("sentinel") {
        return Ok(None);
    }
    Ok(Some(resolved))
}

/// Demangles Rust (alternate `{:#}`, stripping hash suffixes) and C++ symbols
/// in-process using the workspace `addr2line` demangler.
#[must_use]
pub fn demangle_symbol(name: &str) -> std::borrow::Cow<'_, str> {
    addr2line::demangle_auto(std::borrow::Cow::Borrowed(name), None)
}

fn format_folded_stack(frames: &[&str]) -> String {
    let mut key = String::new();
    for frame in frames.iter().rev() {
        if !key.is_empty() {
            key.push(';');
        }
        let demangled = demangle_symbol(frame);
        crate::folded::append_escaped_spans(&mut key, &demangled, ":");
    }
    key
}

fn parse_switch_out_samples(
    xml: &str,
    pid: u32,
) -> Result<std::collections::BTreeMap<(u64, u64), Vec<SwitchOutSample>>, String> {
    let doc =
        roxmltree::Document::parse(xml).map_err(|err| format!("invalid xctrace XML: {err}"))?;
    let ids: CellIds<'_, '_> = doc
        .descendants()
        .filter_map(|n| n.attribute("id").map(|id| (id, n)))
        .collect();
    let mut index = std::collections::BTreeMap::<(u64, u64), Vec<SwitchOutSample>>::new();
    for row in doc.descendants().filter(|n| n.has_tag_name("row")) {
        let process = cell(row, &ids, "process")?;
        if node_pid(process, &ids, 0)? != Some(pid) {
            continue;
        }
        let thread = cell(row, &ids, "thread")?;
        if let Some(thread_pid) = node_pid(thread, &ids, 0)?
            && thread_pid != pid
        {
            return Err(format!(
                "mismatched xctrace switch sample thread process pid {thread_pid} for target {pid}"
            ));
        }
        let tid = number(thread, &ids, "tid")?;
        let time_ns = number(row, &ids, "event-time")?;
        let state = optional_cell(row, &ids, "thread-state")?
            .and_then(|node| node.text())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let mut frames = Vec::new();
        let stack_node = match optional_cell(row, &ids, "tagged-backtrace")? {
            Some(node) => Some(node),
            None => optional_cell(row, &ids, "backtrace")?,
        };
        if let Some(stack_node) = stack_node {
            collect_frames(stack_node, &ids, 0, &mut frames)?;
        }
        // Standard System Trace exports emit a sentinel/sentinel switch-in marker row
        // alongside the switch-out row at the same timestamp. Skip only clean marker rows.
        if state.is_none() && frames.is_empty() {
            continue;
        }
        let stack = (!frames.is_empty()).then(|| format_folded_stack(&frames));
        index
            .entry((tid, time_ns))
            .or_default()
            .push(SwitchOutSample { state, stack });
    }
    Ok(index)
}

/// Parses System Trace `thread-state` XML together with `context-switch-sample`
/// XML, attributing post-origin blocked intervals via exact `(pid, tid, start_time)`
/// switch-out joins while preserving unmatched and conflicting weights separately.
///
/// # Errors
/// Returns an error for invalid XML, broken references, mismatched process/thread
/// PIDs, unsupported thread states, arithmetic overflow, or no target rows.
pub fn parse_thread_states_with_stacks(
    thread_state_xml: &str,
    context_switch_sample_xml: &str,
    pid: u32,
) -> Result<ThreadStates, String> {
    let mut folded_entries = std::collections::BTreeMap::<String, (u64, usize)>::new();
    let (mut states, mut report) = visit_blocked_stacks(
        thread_state_xml,
        context_switch_sample_xml,
        pid,
        |interval, _, outcome| {
            let entry = folded_entries
                .entry(outcome.unwrap_or_else(|label| label).to_owned())
                .or_default();
            entry.0 = entry
                .0
                .checked_add(interval.duration_ns)
                .ok_or("xctrace stack weight overflow")?;
            entry.1 += 1;
            Ok(())
        },
    )?;

    let mut folded = String::new();
    let mut stacks = Vec::with_capacity(folded_entries.len());
    let mut folded_total_ns = 0_u64;
    for (stack, (weight_ns, intervals)) in folded_entries {
        if weight_ns > 0 {
            let _ = writeln!(folded, "{stack} {weight_ns}");
        }
        folded_total_ns = folded_total_ns
            .checked_add(weight_ns)
            .ok_or("xctrace folded total overflow")?;
        stacks.push(BlockedStackEntry {
            stack,
            weight_ns,
            intervals,
        });
    }
    stacks.sort_by_key(|entry| (std::cmp::Reverse(entry.weight_ns), entry.stack.clone()));
    report.folded_total_ns = folded_total_ns;
    report.stacks = stacks;
    report.folded = folded;
    states.blocked_stacks = Some(report);
    Ok(states)
}

/// Visit exactly the intervals charged to the OS graph. Errors in the stack
/// join are folded as diagnostic buckets and must never acquire task frames.
pub(crate) fn visit_blocked_stacks(
    thread_state_xml: &str,
    context_switch_sample_xml: &str,
    pid: u32,
    mut visit: impl FnMut(
        &ChargedBlockedInterval,
        &str,
        Result<&str, &'static str>,
    ) -> Result<(), String>,
) -> Result<(ThreadStates, BlockedStackReport), String> {
    let mut names = ThreadNames::new();
    let (states, charged_intervals) = parse_thread_states_inner(&mut names, thread_state_xml, pid)?;
    let samples = parse_switch_out_samples(context_switch_sample_xml, pid)?;
    let mut report = BlockedStackReport::default();

    for interval in charged_intervals {
        let outcome = match samples.get(&(interval.tid, interval.start_ns)) {
            None => Err(("[unmatched:no_sample]", &mut report.unmatched_no_sample)),
            Some(entries)
                if entries
                    .iter()
                    .any(|e| e.state.as_deref() != Some("Blocked")) =>
            {
                Err(("[conflict:state]", &mut report.conflicting_state))
            }
            Some(entries) => {
                let mut distinct_stack: Option<&str> = None;
                let mut has_empty = false;
                let mut conflict = false;
                for entry in entries {
                    match entry.stack.as_deref() {
                        None => has_empty = true,
                        Some(stack) => match distinct_stack {
                            None => distinct_stack = Some(stack),
                            Some(existing) if existing == stack => {}
                            Some(_) => conflict = true,
                        },
                    }
                }
                if conflict || (has_empty && distinct_stack.is_some()) {
                    Err(("[conflict:stack]", &mut report.conflicting_stack))
                } else if let Some(stack) = distinct_stack {
                    if entries.len() > 1 {
                        report.duplicate_switch_out_collisions += entries.len() - 1;
                    }
                    Ok(stack)
                } else {
                    Err((
                        "[unmatched:missing_stack]",
                        &mut report.unmatched_missing_stack,
                    ))
                }
            }
        };

        let resolved = match outcome {
            Ok(stack) => {
                report.attributed_ns = report
                    .attributed_ns
                    .checked_add(interval.duration_ns)
                    .ok_or("xctrace attributed blocked time overflow")?;
                report.attributed_intervals += 1;
                Ok(stack)
            }
            Err((label, bucket)) => {
                bucket.add(
                    interval.duration_ns,
                    "xctrace unattributed blocked time overflow",
                )?;
                report.unattributed_ns = report
                    .unattributed_ns
                    .checked_add(interval.duration_ns)
                    .ok_or("xctrace unattributed blocked time overflow")?;
                report.unattributed_intervals += 1;
                Err(label)
            }
        };
        visit(&interval, &names[&interval.tid], resolved)?;
    }
    Ok((states, report))
}

#[derive(Default)]
pub(crate) struct SampleLocation {
    pub(crate) beam_image: bool,
    pub(crate) tid: Option<u64>,
    pub(crate) name: Option<String>,
    pub(crate) core: Option<u64>,
    pub(crate) time: Option<u64>,
    pub(crate) weight: u64,
}

fn sample_location<'a, 'input>(
    row: roxmltree::Node<'a, 'input>,
    ids: &CellIds<'a, 'input>,
) -> Result<SampleLocation, String> {
    let optional = |node: roxmltree::Node<'a, 'input>, name: &str| {
        node.children()
            .find(|n| n.has_tag_name(name))
            .map(|n| resolve_cell(n, ids))
            .transpose()
    };
    let integer = |node: roxmltree::Node<'a, 'input>| node.text()?.trim().parse().ok();
    let thread = optional(row, "thread")?;
    let tid = if let Some(t) = thread {
        optional(t, "tid")?.and_then(integer)
    } else {
        None
    };
    Ok(SampleLocation {
        beam_image: false,
        tid,
        name: thread.and_then(|t| t.attribute("fmt")).map(str::to_owned),
        core: optional(row, "core")?.and_then(integer),
        time: optional(row, "sample-time")?.and_then(integer),
        weight: 0,
    })
}

#[cfg(test)]
mod beam_image_tests {
    use super::visit_cpu_profile;
    #[test]
    fn only_target_frames_can_supply_emulator_evidence() {
        let xml = r#"<trace>
        <row><process><pid>42</pid></process><weight>1</weight><backtrace><frame name="vm"><binary id="123" name="beam.smp"/></frame></backtrace></row>
        <row><process><pid>43</pid></process><weight>2</weight><backtrace><frame name="beam.smp"/></backtrace></row>
        <row><process><pid>44</pid></process><weight>3</weight><backtrace><frame name="gc"><binary ref="123"/></frame></backtrace></row>
        </trace>"#;
        for (pid, expected) in [(42, true), (43, false), (44, true)] {
            let mut observed = None;
            visit_cpu_profile(xml, Some(pid), |_, _, location| {
                observed = Some(location.beam_image);
                Ok(())
            })
            .unwrap();
            assert_eq!(observed, Some(expected));
        }
    }
}
