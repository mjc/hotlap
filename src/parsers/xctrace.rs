use std::fmt::Write as _;

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct XctraceCpuProfile {
    pub rows: Vec<XctraceCpuRow>,
    pub total_weight: f64,
    pub weight_unit: XctraceWeightUnit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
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
        if weight_unit.is_some_and(|unit| unit != row_unit)
            || weight_cells.any(|cell| cell.tag_name() != weight.tag_name())
        {
            return Err("mixed xctrace weight units (nanoseconds and cycles)".to_string());
        }
        weight_unit = Some(row_unit);
        let raw = resolve_cell(weight, &ids)?
            .text()
            .unwrap_or_default()
            .trim();
        let weight = raw.parse::<f64>().ok();
        let Some(weight) = weight.filter(|value| value.is_finite() && *value >= 0.0) else {
            continue;
        };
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
            collect_frames(stack, &ids, 0, &mut frames)?;
        }
        sample(&frames, raw, sample_location(row, &ids)?)?;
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
) -> Result<(), String> {
    if depth >= 32 {
        return Err("cyclic or deeply nested xctrace backtrace".to_string());
    }
    let stack = resolve_cell(stack, ids)?;
    for child in stack.children().filter(roxmltree::Node::is_element) {
        let child = resolve_cell(child, ids)?;
        if child.has_tag_name("frame") {
            frames.extend(
                child
                    .attribute("name")
                    .or_else(|| child.text())
                    .or_else(|| child.attribute("addr"))
                    .map(str::trim)
                    .filter(|name| !name.is_empty()),
            );
        } else if child.has_tag_name("backtrace") {
            collect_frames(child, ids, depth + 1, frames)?;
        }
    }
    Ok(())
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

pub(crate) fn parse_syscalls(xml: &str, pid: u32) -> Result<super::strace::StraceSummary, String> {
    let mut result = super::strace::StraceSummary {
        total_calls: 0,
        total_seconds: 0.0,
        by_syscall: std::collections::BTreeMap::new(),
    };
    visit_intervals(xml, pid, |row, ids, ns| {
        let call = cell(row, ids, "syscall")?;
        let name = call
            .attribute("fmt")
            .or_else(|| call.text())
            .filter(|s| !s.trim().is_empty())
            .ok_or("missing xctrace syscall name")?;
        result.add_call(
            Some(name),
            std::time::Duration::from_nanos(ns).as_secs_f64(),
        );
        Ok(())
    })?;
    if result.total_calls == 0 {
        return Err("no xctrace syscall intervals for target PID".into());
    }
    Ok(result)
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct ThreadTimes {
    tid: u64,
    blocked_ns: u64,
    runnable_ns: u64,
    preempted_ns: u64,
    running_ns: u64,
    interrupted_ns: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct ThreadStates {
    target_pid: u32,
    total_blocked_ns: u64,
    threads: Vec<ThreadTimes>,
}

impl ThreadStates {
    pub(crate) fn text(&self) -> String {
        let mut text = format!(
            "pid {} blocked: {} ns\n",
            self.target_pid, self.total_blocked_ns
        );
        for t in &self.threads {
            let _ = writeln!(
                text,
                "tid {} blocked={} runnable={} preempted={} running={} interrupted={} ns",
                t.tid, t.blocked_ns, t.runnable_ns, t.preempted_ns, t.running_ns, t.interrupted_ns
            );
        }
        text
    }
}

pub(crate) fn parse_thread_states(xml: &str, pid: u32) -> Result<ThreadStates, String> {
    let mut threads = std::collections::BTreeMap::new();
    let mut total = 0_u64;
    visit_intervals(xml, pid, |row, ids, ns| {
        let state = cell(row, ids, "thread-state")?
            .text()
            .ok_or("missing thread state")?;
        // A zero-origin Blocked interval includes the launch suspension before the
        // process has run. It has no observed switch-out to charge to the target.
        if matches!(state, "Unknown" | "Terminated")
            || (state == "Blocked" && number(row, ids, "start-time")? == 0)
        {
            return Ok(());
        }
        let tid = number(cell(row, ids, "thread")?, ids, "tid")?;
        let thread = threads.entry(tid).or_insert_with(|| ThreadTimes {
            tid,
            ..Default::default()
        });
        let time = match state {
            "Blocked" => {
                total = total
                    .checked_add(ns)
                    .ok_or("xctrace blocked time overflow")?;
                &mut thread.blocked_ns
            }
            "Runnable" => &mut thread.runnable_ns,
            "Preempted" => &mut thread.preempted_ns,
            "Running" => &mut thread.running_ns,
            "Interrupted" => &mut thread.interrupted_ns,
            _ => return Err(format!("unsupported xctrace thread state {state}")),
        };
        *time = time.checked_add(ns).ok_or("xctrace thread time overflow")?;
        Ok(())
    })?;
    if threads.is_empty() {
        return Err("no xctrace thread states for target PID".into());
    }
    Ok(ThreadStates {
        target_pid: pid,
        total_blocked_ns: total,
        threads: threads.into_values().collect(),
    })
}

#[derive(Default)]
pub(crate) struct SampleLocation {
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
        tid,
        name: thread.and_then(|t| t.attribute("fmt")).map(str::to_owned),
        core: optional(row, "core")?.and_then(integer),
        time: optional(row, "sample-time")?.and_then(integer),
        weight: 0,
    })
}
