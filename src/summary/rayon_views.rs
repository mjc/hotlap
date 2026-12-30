//! Derived and explicit Rayon flamegraph view lanes.
//!
//! CPU drilldown views (`rayon_scheduler`, `rayon_iterator`, `rayon_application`)
//! partition recorded CPU stacks using [`crate::summary::rayon::classify_lane`].
//! Explicit worker, queue-delay, and critical-path lanes are only exposed when
//! their recorded folded artifacts exist and validate:
//!
//! - `stacks.rayon.workers.folded` — native CPU unit matching the run's OS
//!   stacks. Every non-empty, non-comment line MUST start with frame 0 set to
//!   `[worker] <escaped_worker_id>` (encoded with [`format_worker_frame`] using
//!   [`crate::folded::task_frame`]), where `<worker_id>` is a direct recorder
//!   identity such as `tid:202` or `pool:images/tid:8`, never a shared thread
//!   name. Frames `1..` hold the exact root-to-leaf call stack.
//! - `stacks.rayon.queue.folded` — HSTL queue delay in `nanoseconds`.
//! - `stacks.rayon.critical.folded` — HSTL critical path duration in
//!   `nanoseconds`.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

use serde::Serialize;

use crate::analysis::{
    self, AnalysisSource, ResolvedAnalysisInput, is_beam_sidecar_capture, parse_folded_line_exact,
};
use crate::artifacts;
use crate::backends::BackendResult;
use crate::flamegraph::render::FlamegraphLane;
use crate::flamegraph::{BuiltinFlamegraphRenderer, MultiLaneFlamegraphRequest};
use crate::folded::{printable_field, task_frame, task_frame_text};
use crate::summary::rayon::classify_lane;

pub const STACKS_RAYON_WORKERS_FOLDED: &str = "stacks.rayon.workers.folded";
pub const STACKS_RAYON_QUEUE_FOLDED: &str = "stacks.rayon.queue.folded";
pub const STACKS_RAYON_CRITICAL_FOLDED: &str = "stacks.rayon.critical.folded";

pub const LANE_RAYON_SCHEDULER: &str = "rayon_scheduler";
pub const LANE_RAYON_ITERATOR: &str = "rayon_iterator";
pub const LANE_RAYON_APPLICATION: &str = "rayon_application";
pub const LANE_RAYON_WORKERS: &str = "rayon_workers";
pub const LANE_RAYON_WORKER_PREFIX: &str = "rayon_worker:";
pub const LANE_RAYON_QUEUE: &str = "rayon_queue";
pub const LANE_RAYON_CRITICAL: &str = "rayon_critical";

pub const WORKER_FRAME_PREFIX: &str = "[worker] ";

const MAX_ERROR_WORKERS: usize = 16;

/// Exact mutually exclusive weight partition of a CPU folded stack file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct RayonExclusiveTotals {
    pub total: u64,
    pub scheduler: u64,
    pub iterator: u64,
    pub application: u64,
    pub non_rayon: u64,
}

/// Formats frame 0 for `stacks.rayon.workers.folded` from a direct worker ID.
///
/// Replaces control and bidi characters with spaces and escapes `%` / `;` via
/// [`task_frame`] so folded stack boundaries stay reversible.
///
/// # Errors
///
/// Returns `InvalidData` when `worker_id` is empty or whitespace-only.
pub fn format_worker_frame(worker_id: &str) -> io::Result<String> {
    let sanitized = printable_field(worker_id);
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return Err(invalid_data("worker ID must not be empty"));
    }
    Ok(format!("{WORKER_FRAME_PREFIX}{}", task_frame(trimmed)))
}

/// Parses and unescapes a `[worker] <id>` root frame from
/// `stacks.rayon.workers.folded`.
#[must_use]
pub fn parse_worker_frame(raw_frame: &str) -> Option<String> {
    let encoded = raw_frame.strip_prefix(WORKER_FRAME_PREFIX)?;
    let decoded = task_frame_text(encoded);
    (!decoded.trim().is_empty()).then_some(decoded)
}

#[must_use]
pub(crate) fn is_cpu_view_lane(lane: &str) -> bool {
    matches!(
        lane,
        LANE_RAYON_SCHEDULER | LANE_RAYON_ITERATOR | LANE_RAYON_APPLICATION
    )
}

#[must_use]
pub(crate) fn is_empty_worker_lane(lane: &str) -> bool {
    lane.strip_prefix(LANE_RAYON_WORKER_PREFIX)
        .is_some_and(|id| id.trim().is_empty())
}

#[must_use]
pub(crate) fn requested_worker_id(lane: &str) -> Option<&str> {
    lane.strip_prefix(LANE_RAYON_WORKER_PREFIX)
        .filter(|id| !id.trim().is_empty())
}

#[must_use]
pub(crate) fn is_rayon_view_lane(lane: &str) -> bool {
    is_cpu_view_lane(lane)
        || matches!(
            lane,
            LANE_RAYON_WORKERS | LANE_RAYON_QUEUE | LANE_RAYON_CRITICAL
        )
        || lane.starts_with(LANE_RAYON_WORKER_PREFIX)
}

#[must_use]
pub(crate) fn uses_worker_frame_normalization(lane: Option<&str>, scope: Option<&str>) -> bool {
    let matches =
        |value: &str| value == LANE_RAYON_WORKERS || value.starts_with(LANE_RAYON_WORKER_PREFIX);
    lane.is_some_and(matches) || scope.is_some_and(matches)
}

#[must_use]
pub(crate) fn uses_task_frame_normalization(lane: Option<&str>, scope: Option<&str>) -> bool {
    let matches = |value: &str| matches!(value, LANE_RAYON_QUEUE | LANE_RAYON_CRITICAL);
    lane.is_some_and(matches) || scope.is_some_and(matches)
}

#[must_use]
pub(crate) fn is_cpu_source_allowed(source: &AnalysisSource) -> bool {
    source.quantity != "off_cpu_wait"
        && !matches!(
            source.scope.as_deref(),
            Some(
                "beam"
                    | "tasks_busy"
                    | "tasks_scheduled"
                    | "stitched_os_threads"
                    | "workload_process_and_threads"
            )
        )
}

/// Validates explicit worker artifacts or filters folded stacks for a derived
/// Rayon analysis lane (`rayon_scheduler`, `rayon_iterator`,
/// `rayon_application`, or `rayon_worker:<id>`).
pub(crate) fn filter_folded_for_lane<'a>(
    folded: &'a str,
    lane: Option<&str>,
    source_path: &str,
) -> io::Result<Cow<'a, str>> {
    let Some(lane_id) = lane else {
        return Ok(Cow::Borrowed(folded));
    };
    if lane_id == LANE_RAYON_WORKERS {
        validate_worker_folded_stacks(folded, source_path)?;
        return Ok(Cow::Borrowed(folded));
    }
    if let Some(worker_id) = lane_id.strip_prefix(LANE_RAYON_WORKER_PREFIX) {
        return filter_worker_folded(folded, worker_id, source_path).map(Cow::Owned);
    }
    let Some(target) = target_cpu_class(lane_id) else {
        return Ok(Cow::Borrowed(folded));
    };
    filter_cpu_folded(folded, lane_id, target, source_path).map(Cow::Owned)
}

/// Reconciles exclusive CPU stack weights across Rayon scheduler, iterator,
/// application, and non-Rayon stacks in a single pass.
///
/// # Errors
///
/// Returns `InvalidData` on malformed folded lines or overflowing weights.
pub fn reconcile_cpu_folded(folded: &str) -> io::Result<RayonExclusiveTotals> {
    let (_, totals) = partition_cpu_folded(folded)?;
    Ok(totals)
}

#[derive(Default)]
struct RayonCpuPartitions {
    scheduler: String,
    iterator: String,
    application: String,
}

fn partition_cpu_folded(folded: &str) -> io::Result<(RayonCpuPartitions, RayonExclusiveTotals)> {
    let mut parts = RayonCpuPartitions::default();
    let mut totals = RayonExclusiveTotals {
        total: 0,
        scheduler: 0,
        iterator: 0,
        application: 0,
        non_rayon: 0,
    };
    let mut frames = Vec::new();
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (stack, weight) = parse_folded_line_exact(line, line_number + 1)?;
        if weight == 0 {
            continue;
        }
        totals.total = checked_add(totals.total, weight, "total sample weight overflow")?;
        frames.clear();
        frames.extend(stack.split(';'));
        match classify_lane(&frames) {
            Some("scheduler") => {
                totals.scheduler =
                    checked_add(totals.scheduler, weight, "scheduler weight overflow")?;
                let _ = writeln!(parts.scheduler, "{line}");
            }
            Some("iterator") => {
                totals.iterator = checked_add(totals.iterator, weight, "iterator weight overflow")?;
                let _ = writeln!(parts.iterator, "{line}");
            }
            Some("application") => {
                totals.application =
                    checked_add(totals.application, weight, "application weight overflow")?;
                let _ = writeln!(parts.application, "{line}");
            }
            _ => {
                totals.non_rayon =
                    checked_add(totals.non_rayon, weight, "non-Rayon weight overflow")?;
            }
        }
    }
    Ok((parts, totals))
}

/// Builds independent flamegraph lanes for the Rayon views supported by `dir`.
///
/// Emits CPU drilldown lanes (`rayon_scheduler`, `rayon_iterator`,
/// `rayon_application`) only when `dir` contains a CPU `stacks.folded` capture
/// with matching Rayon stacks. Explicit worker, queue-delay, and critical-path
/// lanes are included only when their corresponding folded artifacts exist and
/// validate.
///
/// # Errors
///
/// Returns an error if resolving, reading, or validating an existing artifact
/// fails.
pub fn build_rayon_flamegraph_lanes(dir: &Path) -> io::Result<Vec<FlamegraphLane>> {
    if is_beam_sidecar_capture(dir)? {
        return Ok(Vec::new());
    }
    let mut lanes = Vec::new();
    if path_entry_exists(&dir.join(artifacts::STACKS_FOLDED))
        && let ResolvedAnalysisInput::FoldedStacks { path, source, .. } =
            analysis::resolve_analysis_input(dir, Some("os_threads"))?
        && is_cpu_source_allowed(&source)
    {
        let folded = std::fs::read_to_string(&path)?;
        let (parts, _) = partition_cpu_folded(&folded)?;
        let count_name = count_name_for_unit(&source.unit);
        for (lane_id, title, body) in [
            (LANE_RAYON_SCHEDULER, "Rayon Scheduler", parts.scheduler),
            (LANE_RAYON_ITERATOR, "Rayon Iterators", parts.iterator),
            (
                LANE_RAYON_APPLICATION,
                "Rayon Application",
                parts.application,
            ),
        ] {
            if !body.is_empty() {
                lanes.push(FlamegraphLane {
                    id: lane_id.to_owned(),
                    title: title.to_owned(),
                    scope: lane_id.to_owned(),
                    unit: source.unit.clone(),
                    count_name: count_name.to_owned(),
                    folded_stacks: body,
                });
            }
        }
    }
    for (file_name, lane_id, title) in [
        (
            STACKS_RAYON_WORKERS_FOLDED,
            LANE_RAYON_WORKERS,
            "Rayon Workers",
        ),
        (
            STACKS_RAYON_QUEUE_FOLDED,
            LANE_RAYON_QUEUE,
            "Rayon Queue Delay",
        ),
        (
            STACKS_RAYON_CRITICAL_FOLDED,
            LANE_RAYON_CRITICAL,
            "Rayon Critical Path",
        ),
    ] {
        if !path_entry_exists(&dir.join(file_name)) {
            continue;
        }
        if let ResolvedAnalysisInput::FoldedStacks { path, source, .. } =
            analysis::resolve_analysis_input(dir, Some(lane_id))?
        {
            let folded = std::fs::read_to_string(&path)?;
            let validated = filter_folded_for_lane(&folded, Some(lane_id), &source.path)?;
            if has_nonzero_weight(&validated)? {
                lanes.push(FlamegraphLane {
                    id: lane_id.to_owned(),
                    title: title.to_owned(),
                    scope: lane_id.to_owned(),
                    unit: source.unit.clone(),
                    count_name: count_name_for_unit(&source.unit).to_owned(),
                    folded_stacks: validated.into_owned(),
                });
            }
        }
    }
    Ok(lanes)
}

/// Renders all available Rayon flamegraph lanes for `dir` into `output` using
/// Hot Lap's native multi-lane SVG renderer.
///
/// Returns the lane IDs included in the rendered SVG.
///
/// # Errors
///
/// Returns an error when no Rayon view lanes exist or when reading, validating,
/// or rendering fails.
pub fn render_rayon_views_svg(
    dir: &Path,
    title: &str,
    output: &Path,
) -> BackendResult<Vec<String>> {
    let lanes = build_rayon_flamegraph_lanes(dir)?;
    if lanes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "directory '{}' contains no Rayon view stacks",
                printable_field(&dir.display().to_string())
            ),
        )
        .into());
    }
    let lane_ids = lanes.iter().map(|lane| lane.id.clone()).collect();
    let request = MultiLaneFlamegraphRequest {
        title: title.to_owned(),
        subtitle: Some(
            "Each lane uses its own independent scale; do not sum across lanes.".to_owned(),
        ),
        lanes,
        output: output.to_path_buf(),
    };
    BuiltinFlamegraphRenderer.render_lanes(&request)?;
    Ok(lane_ids)
}

fn target_cpu_class(lane: &str) -> Option<&'static str> {
    match lane {
        LANE_RAYON_SCHEDULER => Some("scheduler"),
        LANE_RAYON_ITERATOR => Some("iterator"),
        LANE_RAYON_APPLICATION => Some("application"),
        _ => None,
    }
}

fn filter_cpu_folded(
    folded: &str,
    lane_id: &str,
    target: &str,
    source_path: &str,
) -> io::Result<String> {
    let mut filtered = String::new();
    let mut matched_weight = 0_u64;
    let mut frames = Vec::new();
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (stack, weight) = parse_folded_line_exact(line, line_number + 1)?;
        if weight == 0 {
            continue;
        }
        frames.clear();
        frames.extend(stack.split(';'));
        if classify_lane(&frames) == Some(target) {
            matched_weight = checked_add(matched_weight, weight, "filtered lane weight overflow")?;
            let _ = writeln!(filtered, "{line}");
        }
    }
    if matched_weight == 0 {
        return Err(invalid_data(format!(
            "lane '{}' has no matching Rayon stacks in '{}'",
            printable_field(lane_id),
            printable_field(source_path)
        )));
    }
    Ok(filtered)
}

fn parse_worker_line<'a>(
    line: &'a str,
    line_number: usize,
    source_path: &str,
) -> io::Result<(&'a str, Option<&'a str>, String, u64)> {
    let (stack, weight) = parse_folded_line_exact(line, line_number)?;
    let (first, rest) = match stack.split_once(';') {
        Some((head, tail)) => (head, Some(tail)),
        None => (stack, None),
    };
    let Some(id) = parse_worker_frame(first) else {
        return Err(invalid_data(format!(
            "line {line_number}: expected '{WORKER_FRAME_PREFIX}<id>' root frame in '{}'",
            printable_field(source_path)
        )));
    };
    Ok((first, rest, id, weight))
}

fn validate_worker_folded_stacks(folded: &str, source_path: &str) -> io::Result<()> {
    let mut nonzero_weight = 0_u64;
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (_, _, _, weight) = parse_worker_line(line, line_number + 1, source_path)?;
        nonzero_weight = checked_add(nonzero_weight, weight, "worker stack weight overflow")?;
    }
    if nonzero_weight == 0 {
        return Err(invalid_data(format!(
            "worker folded stacks '{}' contain no non-zero weights",
            printable_field(source_path)
        )));
    }
    Ok(())
}

fn filter_worker_folded(folded: &str, worker_id: &str, source_path: &str) -> io::Result<String> {
    if worker_id.trim().is_empty() {
        return Err(invalid_data(
            "worker lane requires a non-empty worker ID after 'rayon_worker:'",
        ));
    }
    let mut filtered = String::new();
    let mut matched_weight = 0_u64;
    let mut seen_workers = BTreeSet::new();
    let mut workers_truncated = false;
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (first, rest, id, weight) = parse_worker_line(line, line_number + 1, source_path)?;
        if weight == 0 {
            continue;
        }
        if !seen_workers.contains(&id) {
            if seen_workers.len() < MAX_ERROR_WORKERS {
                seen_workers.insert(id.clone());
            } else {
                workers_truncated = true;
            }
        }
        if id == worker_id {
            matched_weight = checked_add(matched_weight, weight, "worker stack weight overflow")?;
            let target_stack = rest.unwrap_or(first);
            let _ = writeln!(filtered, "{target_stack} {weight}");
        }
    }
    if matched_weight == 0 {
        if seen_workers.is_empty() {
            return Err(invalid_data(format!(
                "worker folded stacks '{}' contain no non-zero weights",
                printable_field(source_path)
            )));
        }
        let mut available = seen_workers
            .iter()
            .map(|id| printable_field(id))
            .collect::<Vec<_>>()
            .join(", ");
        if workers_truncated {
            available.push_str(", ...");
        }
        return Err(invalid_data(format!(
            "unknown Rayon worker '{}' in '{}' (available workers: {available})",
            printable_field(worker_id),
            printable_field(source_path)
        )));
    }
    Ok(filtered)
}

fn has_nonzero_weight(folded: &str) -> io::Result<bool> {
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (_, weight) = parse_folded_line_exact(line, line_number + 1)?;
        if weight > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn path_entry_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn count_name_for_unit(unit: &str) -> &'static str {
    match unit {
        "nanoseconds" => "ns",
        "microseconds" => "us",
        "milliseconds" => "ms",
        "cycles" => "cycles",
        "samples" => "samples",
        _ => "units",
    }
}

fn checked_add(lhs: u64, rhs: u64, message: &str) -> io::Result<u64> {
    lhs.checked_add(rhs).ok_or_else(|| invalid_data(message))
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
