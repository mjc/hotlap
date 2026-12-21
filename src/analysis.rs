use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashSet;
use serde::Serialize;

use crate::artifacts::{self, ArtifactLayout};
use crate::flamegraph::analysis::{
    CategoryRule, FlamegraphCategory, FlamegraphDelta, FlamegraphEntry, FlamegraphProfile,
    ParsedSvgLane, category_name, count_as_f64, count_entries, parse_report_lane_with_metadata,
    percentage, syscall_name, top_entries,
};

pub const PROFILE_REPORT_SCHEMA_VERSION: u32 = 1;
pub const UNKNOWN_VALUE: &str = "unknown";

const FOLDED_LANE_FILES: &[(&str, &str)] = &[
    ("stitched_os_threads", artifacts::STACKS_STITCHED_FOLDED),
    ("os_threads", artifacts::STACKS_FOLDED),
    ("tasks_busy", artifacts::STACKS_TASKS_BUSY_FOLDED),
    ("tasks_scheduled", artifacts::STACKS_TASKS_SCHEDULED_FOLDED),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisSourceKind {
    FoldedStacks,
    LegacySvg,
}

impl AnalysisSourceKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FoldedStacks => "folded_stacks",
            Self::LegacySvg => "legacy_svg",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AnalysisSource {
    pub kind: AnalysisSourceKind,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Explicit measurement unit (for example `"nanoseconds"`, `"cycles"`,
    /// `"samples"`), or `"unknown"` when the source does not declare one.
    pub unit: String,
    /// Explicit count basis (for example `"weight"`, `"period_weight"`,
    /// `"duration"`, `"samples"`, `"legacy_svg_ranges"`).
    pub count_basis: String,
    /// Event kind declared by capture metadata, or `"unknown"`.
    pub event_kind: String,
}

impl AnalysisSource {
    #[must_use]
    pub fn standalone_folded(path: &Path) -> Self {
        Self {
            kind: AnalysisSourceKind::FoldedStacks,
            path: path.display().to_string(),
            lane: None,
            scope: None,
            unit: UNKNOWN_VALUE.to_owned(),
            count_basis: "weight".to_owned(),
            event_kind: UNKNOWN_VALUE.to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct AnalysisCapabilities {
    pub has_timestamps: bool,
    pub has_alloc_lifetimes: bool,
    pub has_sched_waits: bool,
    pub has_async_tasks: bool,
    pub has_symbols: bool,
    pub has_loss_metadata: bool,
    pub is_legacy_svg_import: bool,
}

impl AnalysisCapabilities {
    #[must_use]
    pub const fn standalone_folded() -> Self {
        Self {
            has_timestamps: false,
            has_alloc_lifetimes: false,
            has_sched_waits: false,
            has_async_tasks: false,
            has_symbols: true,
            has_loss_metadata: false,
            is_legacy_svg_import: false,
        }
    }

    #[must_use]
    pub const fn legacy_svg() -> Self {
        Self {
            has_timestamps: false,
            has_alloc_lifetimes: false,
            has_sched_waits: false,
            has_async_tasks: false,
            has_symbols: true,
            has_loss_metadata: false,
            is_legacy_svg_import: true,
        }
    }
}

/// Raw-depth inclusive accounting entry where recursive occurrences in a single
/// stack are counted separately and may exceed 100% of `total_samples`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RawDepthEntry {
    pub name: String,
    pub samples: u128,
    pub percent: f64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProfileRecursionSummary {
    /// Folded stack rows containing at least one repeated symbol name.
    pub recursive_entries: usize,
    /// Distinct symbol names that appeared more than once in at least one row.
    pub recursive_symbols: usize,
    /// Maximum call-stack depth observed (unavailable from legacy SVGs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
}

/// Structured, source-agnostic analysis profile built directly from recorded
/// stacks before rendering, or from a legacy SVG fallback with fidelity caveats.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileAnalysis {
    pub schema_version: u32,
    pub source: AnalysisSource,
    pub capabilities: AnalysisCapabilities,
    pub warnings: Vec<String>,
    pub recursion: ProfileRecursionSummary,
    /// Exact total weight in `source.unit`.
    pub total_samples: u64,
    /// Collapsed inclusive accounting (each distinct symbol counted once per
    /// stack; never exceeds 100%).
    pub inclusive: Vec<FlamegraphEntry>,
    /// Raw-depth inclusive accounting (every occurrence in a stack counted;
    /// recursive symbols may exceed 100%). `None` for legacy SVG imports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_depth_inclusive: Option<Vec<RawDepthEntry>>,
    /// Exact self accounting (deepest frame per stack; partitions
    /// `total_samples` without overlap).
    pub self_samples: Vec<FlamegraphEntry>,
    pub categories: Vec<FlamegraphCategory>,
    pub syscalls: Vec<FlamegraphEntry>,
    pub any_syscall_samples: u64,
}

impl ProfileAnalysis {
    #[must_use]
    pub(crate) fn from_legacy_svg(parsed: ParsedSvgLane, path: &Path) -> Self {
        let unit = parsed
            .unit
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| UNKNOWN_VALUE.to_owned());
        let mut warnings = vec![
            "legacy SVG fallback: source folded stacks were unavailable; analysis ran on rendered SVG"
                .to_owned(),
            "SVG min_width pruning may omit narrow frames and reassign their self weight to visible ancestors"
                .to_owned(),
            "SVG import lacks sample order, timestamps, allocation lifetimes, scheduling waits, and recorder loss metadata"
                .to_owned(),
        ];
        if unit == UNKNOWN_VALUE {
            warnings
                .push("unit is unspecified; SVG title labels may be scaled or rounded".to_owned());
        }
        let profile = parsed.profile;
        Self {
            schema_version: PROFILE_REPORT_SCHEMA_VERSION,
            source: AnalysisSource {
                kind: AnalysisSourceKind::LegacySvg,
                path: path.display().to_string(),
                lane: parsed.lane,
                scope: parsed.scope,
                unit,
                count_basis: "legacy_svg_ranges".to_owned(),
                event_kind: UNKNOWN_VALUE.to_owned(),
            },
            capabilities: AnalysisCapabilities::legacy_svg(),
            warnings,
            recursion: ProfileRecursionSummary {
                recursive_entries: 0,
                recursive_symbols: 0,
                max_depth: None,
            },
            total_samples: profile.total_samples,
            inclusive: profile.inclusive,
            raw_depth_inclusive: None,
            self_samples: profile.self_samples,
            categories: profile.categories,
            syscalls: profile.syscalls,
            any_syscall_samples: profile.any_syscall_samples,
        }
    }

    pub fn recategorize(&mut self, rules: &[CategoryRule], limit: usize, min_percent: f64) {
        let mut categories = BTreeMap::<&str, FlamegraphCategory>::new();
        for entry in &self.self_samples {
            let name = category_name(&entry.name, rules);
            let category = categories
                .entry(name)
                .or_insert_with(|| FlamegraphCategory {
                    name: name.to_owned(),
                    samples: 0,
                    percent: 0.0,
                    inclusive_functions: Vec::new(),
                });
            category.samples += entry.samples;
        }
        for entry in &self.inclusive {
            if entry.percent >= min_percent
                && let Some(category) = categories.get_mut(category_name(&entry.name, rules))
                && category.inclusive_functions.len() < limit
            {
                category.inclusive_functions.push(entry.clone());
            }
        }
        self.categories = categories
            .into_values()
            .map(|mut category| {
                category.percent = percentage(category.samples, self.total_samples);
                category
            })
            .collect();
        self.categories.sort_by(|left, right| {
            right
                .samples
                .cmp(&left.samples)
                .then_with(|| left.name.cmp(&right.name))
        });
    }

    pub fn truncate_for_report(&mut self, limit: usize, min_percent: f64) {
        self.inclusive = top_entries(&self.inclusive, limit, min_percent);
        self.self_samples = top_entries(&self.self_samples, limit, min_percent);
        self.syscalls = top_entries(&self.syscalls, limit, min_percent);
        if let Some(raw_depth) = &mut self.raw_depth_inclusive {
            raw_depth.retain(|entry| entry.percent >= min_percent);
            raw_depth.sort_by(|left, right| {
                right
                    .samples
                    .cmp(&left.samples)
                    .then_with(|| left.name.cmp(&right.name))
            });
            raw_depth.truncate(limit);
        }
    }

    #[must_use]
    pub fn as_flamegraph_profile(&self) -> FlamegraphProfile {
        FlamegraphProfile {
            total_samples: self.total_samples,
            inclusive: self.inclusive.clone(),
            self_samples: self.self_samples.clone(),
            categories: self.categories.clone(),
            syscalls: self.syscalls.clone(),
            any_syscall_samples: self.any_syscall_samples,
        }
    }
}

struct FoldedAccumulator<'a> {
    total_samples: u64,
    any_syscall_samples: u64,
    max_depth: usize,
    recursive_entries: usize,
    recursive_symbols: BTreeSet<&'a str>,
    inclusive_counts: BTreeMap<&'a str, u64>,
    raw_depth_counts: BTreeMap<&'a str, u128>,
    self_counts: BTreeMap<&'a str, u64>,
    syscall_counts: BTreeMap<&'a str, u64>,
    seen_frames: FxHashSet<&'a str>,
    seen_syscalls: FxHashSet<&'a str>,
}

impl<'a> FoldedAccumulator<'a> {
    fn new() -> Self {
        Self {
            total_samples: 0,
            any_syscall_samples: 0,
            max_depth: 0,
            recursive_entries: 0,
            recursive_symbols: BTreeSet::new(),
            inclusive_counts: BTreeMap::new(),
            raw_depth_counts: BTreeMap::new(),
            self_counts: BTreeMap::new(),
            syscall_counts: BTreeMap::new(),
            seen_frames: FxHashSet::default(),
            seen_syscalls: FxHashSet::default(),
        }
    }

    fn record_stack(&mut self, stack: &'a str, weight: u64, line_number: usize) -> io::Result<()> {
        self.total_samples = self
            .total_samples
            .checked_add(weight)
            .ok_or_else(|| invalid_data("total sample weight overflow"))?;

        self.seen_frames.clear();
        self.seen_syscalls.clear();
        let mut depth = 0_usize;
        let mut leaf = None;
        let mut line_recursive = false;
        let mut line_has_syscall = false;

        for frame in stack.split(';') {
            depth += 1;
            leaf = Some(frame);
            let raw_entry = self.raw_depth_counts.entry(frame).or_insert(0);
            *raw_entry = raw_entry
                .checked_add(u128::from(weight))
                .ok_or_else(|| invalid_data("raw-depth inclusive weight overflow"))?;

            if self.seen_frames.insert(frame) {
                let entry = self.inclusive_counts.entry(frame).or_insert(0);
                *entry = entry
                    .checked_add(weight)
                    .ok_or_else(|| invalid_data("inclusive weight overflow"))?;
            } else {
                line_recursive = true;
                self.recursive_symbols.insert(frame);
            }

            if let Some(syscall) = syscall_name(frame) {
                line_has_syscall = true;
                if self.seen_syscalls.insert(syscall) {
                    let entry = self.syscall_counts.entry(syscall).or_insert(0);
                    *entry = entry
                        .checked_add(weight)
                        .ok_or_else(|| invalid_data("syscall weight overflow"))?;
                }
            }
        }

        let Some(leaf_frame) = leaf else {
            return Err(invalid_data(format!(
                "line {line_number}: empty stack frame list"
            )));
        };
        let self_entry = self.self_counts.entry(leaf_frame).or_insert(0);
        *self_entry = self_entry
            .checked_add(weight)
            .ok_or_else(|| invalid_data("self weight overflow"))?;
        if line_has_syscall {
            self.any_syscall_samples = self
                .any_syscall_samples
                .checked_add(weight)
                .ok_or_else(|| invalid_data("total syscall weight overflow"))?;
        }
        if line_recursive {
            self.recursive_entries += 1;
        }
        self.max_depth = self.max_depth.max(depth);
        Ok(())
    }
}

/// Analyzes folded stack text directly without rendering or parsing SVG.
///
/// Preserves exact `u64` weights, non-overlapping self leaf accounting,
/// collapsed-inclusive accounting (counting each distinct symbol once per
/// stack), raw-depth inclusive accounting (counting repeated frames), and
/// deterministic ordering independent of line order or display pruning.
///
/// # Errors
///
/// Rejects malformed lines, non-integer or overflowing weights, empty input,
/// and zero total weight.
pub fn analyze_folded_stacks(
    folded: &str,
    source: AnalysisSource,
    capabilities: AnalysisCapabilities,
) -> io::Result<ProfileAnalysis> {
    let mut acc = FoldedAccumulator::new();
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (stack, weight) = parse_folded_line_exact(line, line_number + 1)?;
        if weight > 0 {
            acc.record_stack(stack, weight, line_number + 1)?;
        }
    }

    if acc.total_samples == 0 {
        return Err(invalid_data("folded stacks contain no non-zero weights"));
    }

    let inclusive = count_entries(acc.inclusive_counts, acc.total_samples);
    let self_samples = count_entries(acc.self_counts, acc.total_samples);
    let syscalls = count_entries(acc.syscall_counts, acc.total_samples);
    let mut raw_depth_inclusive = acc
        .raw_depth_counts
        .into_iter()
        .filter(|(_, samples)| *samples > 0)
        .map(|(name, samples)| RawDepthEntry {
            name: name.to_owned(),
            samples,
            percent: u128_as_f64(samples) / count_as_f64(acc.total_samples) * 100.0,
        })
        .collect::<Vec<_>>();
    raw_depth_inclusive.sort_by(|left, right| {
        right
            .samples
            .cmp(&left.samples)
            .then_with(|| left.name.cmp(&right.name))
    });

    let mut warnings = Vec::new();
    if source.unit == UNKNOWN_VALUE {
        warnings.push(
            "unit is unspecified; folded stacks do not declare a measurement unit".to_owned(),
        );
    }

    let mut analysis = ProfileAnalysis {
        schema_version: PROFILE_REPORT_SCHEMA_VERSION,
        source,
        capabilities,
        warnings,
        recursion: ProfileRecursionSummary {
            recursive_entries: acc.recursive_entries,
            recursive_symbols: acc.recursive_symbols.len(),
            max_depth: Some(acc.max_depth),
        },
        total_samples: acc.total_samples,
        inclusive,
        raw_depth_inclusive: Some(raw_depth_inclusive),
        self_samples,
        categories: Vec::new(),
        syscalls,
        any_syscall_samples: acc.any_syscall_samples,
    };
    analysis.recategorize(&[], 0, 0.0);
    Ok(analysis)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolvedAnalysisInput {
    FoldedStacks {
        path: PathBuf,
        source: AnalysisSource,
        capabilities: AnalysisCapabilities,
    },
    LegacySvg {
        path: PathBuf,
        lane: Option<String>,
    },
}

/// Resolves an analysis target, preferring recorded folded source stacks over
/// rendered SVGs and refusing to silently substitute an SVG for missing or
/// mismatched source input.
///
/// # Errors
///
/// Returns an error when the path does not exist, metadata declared in
/// `run.json` is malformed or references missing folded stack artifacts,
/// multiple lanes require `--lane`, or the requested lane does not exist.
pub fn resolve_analysis_input(
    input: &Path,
    lane: Option<&str>,
) -> io::Result<ResolvedAnalysisInput> {
    if input.is_dir() {
        return resolve_directory_input(input, lane);
    }
    resolve_file_input(input, lane)
}

/// Loads and analyzes a resolved input path directly into a [`ProfileAnalysis`].
///
/// # Errors
///
/// Returns an error when reading or parsing the selected source fails.
pub fn analyze_input(input: &Path, lane: Option<&str>) -> io::Result<ProfileAnalysis> {
    match resolve_analysis_input(input, lane)? {
        ResolvedAnalysisInput::FoldedStacks {
            path,
            source,
            capabilities,
        } => {
            let folded = std::fs::read_to_string(&path)?;
            analyze_folded_stacks(&folded, source, capabilities)
        }
        ResolvedAnalysisInput::LegacySvg { path, lane } => {
            let svg = std::fs::read_to_string(&path)?;
            let parsed = parse_report_lane_with_metadata(&svg, lane.as_deref())?;
            Ok(ProfileAnalysis::from_legacy_svg(parsed, &path))
        }
    }
}

/// Rejects diffs across explicitly incompatible units or lane scopes.
///
/// # Errors
///
/// Returns `InvalidData` when both sides declare known units or scopes that do
/// not match.
pub fn validate_diff_compatibility(
    before: &AnalysisSource,
    after: &AnalysisSource,
) -> io::Result<()> {
    if before.unit != UNKNOWN_VALUE && after.unit != UNKNOWN_VALUE && before.unit != after.unit {
        return Err(invalid_data(format!(
            "cannot diff incompatible units: '{}' vs '{}'",
            before.unit, after.unit
        )));
    }
    if let (Some(left), Some(right)) = (before.scope.as_deref(), after.scope.as_deref())
        && left != right
    {
        return Err(invalid_data(format!(
            "cannot diff incompatible scopes: '{left}' vs '{right}'"
        )));
    }
    Ok(())
}

/// Renders a full [`ProfileAnalysis`] report in JSON or human-readable text
/// derived from the exact same structured values.
///
/// # Errors
///
/// Returns an error if JSON serialization or text formatting fails.
pub fn render_analysis_report(
    analysis: &ProfileAnalysis,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(analysis).map(|mut text| {
            text.push('\n');
            text
        });
    }
    let unit_label = if analysis.source.unit == UNKNOWN_VALUE {
        if analysis.capabilities.is_legacy_svg_import {
            "sample units"
        } else {
            "units (unit: unknown)"
        }
    } else {
        analysis.source.unit.as_str()
    };
    let mut output = format!("{} {unit_label}\n", analysis.total_samples);
    let _ = write!(
        output,
        "Source: {} ({}) [unit={}, basis={}, event={}",
        analysis.source.kind.as_str(),
        analysis.source.path,
        analysis.source.unit,
        analysis.source.count_basis,
        analysis.source.event_kind,
    );
    if let Some(lane) = &analysis.source.lane {
        let _ = write!(output, ", lane={lane}");
    }
    if let Some(scope) = &analysis.source.scope {
        let _ = write!(output, ", scope={scope}");
    }
    output.push_str("]\n");
    for warning in &analysis.warnings {
        let _ = writeln!(output, "Warning: {warning}");
    }
    if let Some(max_depth) = analysis.recursion.max_depth {
        let _ = writeln!(
            output,
            "Recursion: {} recursive rows, {} recursive symbols, max depth {max_depth}",
            analysis.recursion.recursive_entries, analysis.recursion.recursive_symbols
        );
    }
    let self_heading = if analysis.capabilities.is_legacy_svg_import {
        "Self coverage (deepest visible frame)"
    } else {
        "Self coverage (exact leaf frame)"
    };
    let category_heading =
        if analysis.capabilities.is_legacy_svg_import && analysis.source.unit == UNKNOWN_VALUE {
            "Exclusive categories (all samples)".to_owned()
        } else {
            format!("Exclusive categories (all {unit_label})")
        };
    for (heading, entries) in [
        ("Inclusive coverage (rows overlap)", &analysis.inclusive),
        (self_heading, &analysis.self_samples),
    ] {
        let _ = writeln!(output, "\n{heading}");
        render_entries_text(&mut output, entries);
    }
    let _ = writeln!(output, "\n{category_heading}");
    render_categories_text(&mut output, &analysis.categories);
    if analysis.any_syscall_samples > 0 {
        let _ = writeln!(output, "\nSyscall coverage (rows may overlap)");
        render_entries_text(&mut output, &analysis.syscalls);
        let _ = writeln!(
            output,
            "Any syscall: {} {unit_label}",
            analysis.any_syscall_samples
        );
    }
    Ok(output)
}

#[must_use]
pub fn render_entries_string(entries: &[FlamegraphEntry]) -> String {
    let mut output = String::new();
    render_entries_text(&mut output, entries);
    output
}

#[must_use]
pub fn render_categories_string(categories: &[FlamegraphCategory]) -> String {
    let mut output = String::new();
    render_categories_text(&mut output, categories);
    output
}

#[must_use]
pub fn render_deltas_string(deltas: &[FlamegraphDelta]) -> String {
    let mut output = String::new();
    for delta in deltas {
        let _ = writeln!(
            output,
            "{:>7.2}% {:>7.2}% {:+7.2}% {:>10} {:>10}  {}",
            delta.before_percent,
            delta.after_percent,
            delta.delta_percent,
            delta.before_samples,
            delta.after_samples,
            delta.name
        );
    }
    output
}

fn render_entries_text(output: &mut String, entries: &[FlamegraphEntry]) {
    for entry in entries {
        let _ = writeln!(
            output,
            "{:>6.2}% {:>10}  {}",
            entry.percent, entry.samples, entry.name
        );
    }
}

fn render_categories_text(output: &mut String, categories: &[FlamegraphCategory]) {
    for category in categories {
        let _ = writeln!(output, "{:>6.2}%  {}", category.percent, category.name);
        for entry in &category.inclusive_functions {
            let _ = writeln!(
                output,
                "    {:>6.2}% inclusive {:>10}  {}",
                entry.percent, entry.samples, entry.name
            );
        }
    }
}

fn resolve_directory_input(dir: &Path, lane: Option<&str>) -> io::Result<ResolvedAnalysisInput> {
    let layout = ArtifactLayout::new(dir.to_path_buf());
    let run_json = read_optional_json(&layout.run_json())?;
    let summary_json = read_optional_json(&layout.summary_json())?;
    check_missing_declared_folded(dir, &layout, run_json.as_ref(), lane)?;

    let available = FOLDED_LANE_FILES
        .iter()
        .filter_map(|&(lane_id, file_name)| {
            let path = dir.join(file_name);
            path.is_file().then_some((lane_id, file_name, path))
        })
        .collect::<Vec<_>>();

    if !available.is_empty() {
        let is_multi_lane = available.len() > 1
            || run_json
                .as_ref()
                .and_then(|v| v.get("record_target"))
                .and_then(serde_json::Value::as_str)
                == Some("command_dual");
        let &(lane_id, _, ref path) = select_folded_lane(dir, &available, lane)?;
        let expose_lane = is_multi_lane || lane_id != "os_threads" || lane.is_some();
        let (source, capabilities) = build_dir_metadata(
            dir,
            path,
            expose_lane.then_some(lane_id),
            lane_id,
            run_json.as_ref(),
            summary_json.as_ref(),
        )?;
        return Ok(ResolvedAnalysisInput::FoldedStacks {
            path: path.clone(),
            source,
            capabilities,
        });
    }

    let svg_path = layout.flamegraph_svg();
    if svg_path.is_file() {
        return Ok(ResolvedAnalysisInput::LegacySvg {
            path: svg_path,
            lane: lane.map(str::to_owned),
        });
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "directory '{}' does not contain folded stack files or {}; for non-flamegraph captures (such as latency or memory), run `hotlap plumbing summarize {}`",
            dir.display(),
            artifacts::FLAMEGRAPH_SVG,
            dir.display(),
        ),
    ))
}

fn check_missing_declared_folded(
    dir: &Path,
    layout: &ArtifactLayout,
    run_json: Option<&serde_json::Value>,
    lane: Option<&str>,
) -> io::Result<()> {
    let Some(entries) = run_json
        .and_then(|manifest| manifest.get("artifacts"))
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(());
    };
    let mut missing = entries
        .iter()
        .filter_map(serde_json::Value::as_str)
        .filter_map(|raw| Path::new(raw).file_name().and_then(|n| n.to_str()))
        .filter(|name| is_known_folded_file_name(name) && !dir.join(name).is_file())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    missing.sort();
    missing.dedup();
    if let Some(requested) = lane {
        if let Some((_, file_name)) = FOLDED_LANE_FILES
            .iter()
            .find(|&&(id, name)| id == requested && missing.iter().any(|m| m == name))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "source stacks '{file_name}' declared in run.json are missing from '{}'; pass '{}' explicitly to use legacy SVG fallback",
                    dir.display(),
                    layout.flamegraph_svg().display()
                ),
            ));
        }
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "source stacks ({}) declared in run.json are missing from '{}'; pass '{}' explicitly to use legacy SVG fallback",
            missing.join(", "),
            dir.display(),
            layout.flamegraph_svg().display()
        ),
    ))
}

fn select_folded_lane<'a>(
    dir: &Path,
    available: &'a [(&'static str, &'static str, PathBuf)],
    lane: Option<&str>,
) -> io::Result<&'a (&'static str, &'static str, PathBuf)> {
    match lane {
        Some(requested) => available
            .iter()
            .find(|&&(id, _, _)| id == requested)
            .ok_or_else(|| {
                let ids = available
                    .iter()
                    .map(|&(id, _, _)| id)
                    .collect::<Vec<_>>()
                    .join(", ");
                invalid_data(format!(
                    "unknown lane '{requested}' in '{}' (available lanes: {ids})",
                    dir.display()
                ))
            }),
        None if available.len() == 1 => Ok(&available[0]),
        None => {
            let ids = available
                .iter()
                .map(|&(id, _, _)| id)
                .collect::<Vec<_>>()
                .join(", ");
            Err(invalid_data(format!(
                "select a stack lane with --lane (available lanes: {ids})"
            )))
        }
    }
}

fn resolve_file_input(path: &Path, lane: Option<&str>) -> io::Result<ResolvedAnalysisInput> {
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("input '{}' does not exist or is not a file", path.display()),
        ));
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    let is_svg = match ext.as_deref() {
        Some("svg") => true,
        Some("folded") => false,
        _ => looks_like_svg(path)?,
    };
    if is_svg {
        Ok(ResolvedAnalysisInput::LegacySvg {
            path: path.to_path_buf(),
            lane: lane.map(str::to_owned),
        })
    } else if lane.is_some() {
        Err(invalid_data(
            "--lane applies to multi-lane run directories or multi-lane SVGs, not standalone folded stack files",
        ))
    } else {
        Ok(ResolvedAnalysisInput::FoldedStacks {
            path: path.to_path_buf(),
            source: AnalysisSource::standalone_folded(path),
            capabilities: AnalysisCapabilities::standalone_folded(),
        })
    }
}

fn looks_like_svg(path: &Path) -> io::Result<bool> {
    use io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = [0_u8; 512];
    let read = file.read(&mut buffer)?;
    let prefix = std::str::from_utf8(&buffer[..read]).unwrap_or("");
    let trimmed = prefix.trim_start_matches('\u{feff}').trim_start();
    Ok(trimmed.starts_with("<svg")
        || trimmed.starts_with("<?xml")
        || trimmed.starts_with("<!DOCTYPE svg"))
}

fn is_known_folded_file_name(file_name: &str) -> bool {
    FOLDED_LANE_FILES
        .iter()
        .any(|&(_, known)| known == file_name)
}

fn build_dir_metadata(
    dir: &Path,
    path: &Path,
    reported_lane: Option<&str>,
    lane_id: &str,
    run_json: Option<&serde_json::Value>,
    summary_json: Option<&serde_json::Value>,
) -> io::Result<(AnalysisSource, AnalysisCapabilities)> {
    let mut capabilities = AnalysisCapabilities::standalone_folded();
    if let Some(has_symbols) = run_json
        .and_then(|v| v.get("requested_controls"))
        .and_then(|v| v.get("symbols"))
        .and_then(serde_json::Value::as_bool)
    {
        capabilities.has_symbols = has_symbols;
    }

    if matches!(
        lane_id,
        "tasks_busy" | "tasks_scheduled" | "stitched_os_threads"
    ) {
        capabilities.has_async_tasks = true;
        capabilities.has_sched_waits = lane_id == "tasks_scheduled";
        let event_kind = match lane_id {
            "tasks_busy" => "task_busy",
            "tasks_scheduled" => "task_scheduled",
            _ => "stitched_os_threads",
        };
        return Ok((
            AnalysisSource {
                kind: AnalysisSourceKind::FoldedStacks,
                path: path.display().to_string(),
                lane: reported_lane.map(str::to_owned),
                scope: Some(lane_id.to_owned()),
                unit: "nanoseconds".to_owned(),
                count_basis: "duration".to_owned(),
                event_kind: event_kind.to_owned(),
            },
            capabilities,
        ));
    }

    let os_run_owned;
    let os_summary_owned;
    let is_dual = run_json
        .and_then(|v| v.get("record_target"))
        .and_then(serde_json::Value::as_str)
        == Some("command_dual");
    let (eff_run, eff_summary) = if is_dual && lane_id == "os_threads" {
        let os_dir = dir.join("os_threads");
        os_run_owned = read_optional_json(&os_dir.join(artifacts::RUN_JSON))?;
        os_summary_owned = read_optional_json(&os_dir.join(artifacts::SUMMARY_JSON))?;
        (
            os_run_owned.as_ref().or(run_json),
            os_summary_owned.as_ref().or(summary_json),
        )
    } else {
        (run_json, summary_json)
    };

    if let Some(profile) = eff_summary.and_then(|v| v.get("profile"))
        && profile.get("lost_records").is_some()
        && profile.get("lost_samples").is_some()
        && profile.get("dropped_samples").is_some()
    {
        capabilities.has_loss_metadata = true;
    }

    let (unit, count_basis, event_kind) = extract_backend_unit_basis_event(eff_run, eff_summary);
    let scope = reported_lane.map(str::to_owned);
    Ok((
        AnalysisSource {
            kind: AnalysisSourceKind::FoldedStacks,
            path: path.display().to_string(),
            lane: reported_lane.map(str::to_owned),
            scope,
            unit: unit.to_owned(),
            count_basis: count_basis.to_owned(),
            event_kind: event_kind.to_owned(),
        },
        capabilities,
    ))
}

fn extract_backend_unit_basis_event<'a>(
    eff_run: Option<&'a serde_json::Value>,
    eff_summary: Option<&'a serde_json::Value>,
) -> (&'a str, &'a str, &'a str) {
    let backend = eff_run
        .and_then(|v| v.get("actual_backend"))
        .and_then(serde_json::Value::as_str);
    let profile_kind = eff_run
        .and_then(|v| v.get("profile_kind"))
        .and_then(serde_json::Value::as_str);
    let measurement = eff_run.and_then(|v| v.get("measurement"));
    let summary_unit = eff_summary.and_then(extract_summary_unit);

    match backend {
        Some("linux_perf") => {
            let event = measurement
                .and_then(|m| m.get("event"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or(UNKNOWN_VALUE);
            let unit = match event {
                "cycles" => "cycles",
                "cpu-clock" | "task-clock" => "nanoseconds",
                _ => summary_unit.unwrap_or(UNKNOWN_VALUE),
            };
            (unit, "period_weight", event)
        }
        Some("macos_xctrace") => {
            let unit = summary_unit
                .or_else(|| {
                    measurement
                        .and_then(|m| m.get("weight_unit"))
                        .and_then(serde_json::Value::as_str)
                })
                .unwrap_or(UNKNOWN_VALUE);
            let basis = if unit == "samples" {
                "samples"
            } else {
                "weight"
            };
            (unit, basis, profile_kind.unwrap_or(UNKNOWN_VALUE))
        }
        Some("offcpu") => (
            summary_unit.unwrap_or(UNKNOWN_VALUE),
            "weight",
            profile_kind.unwrap_or("offcpu"),
        ),
        _ => {
            let unit = summary_unit
                .or_else(|| {
                    measurement
                        .and_then(|m| m.get("weight_unit").or_else(|| m.get("unit")))
                        .and_then(serde_json::Value::as_str)
                })
                .unwrap_or(UNKNOWN_VALUE);
            (unit, "weight", profile_kind.unwrap_or(UNKNOWN_VALUE))
        }
    }
}

fn extract_summary_unit(summary: &serde_json::Value) -> Option<&str> {
    summary
        .get("profile")
        .and_then(|v| v.get("weight_unit"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            summary
                .get("weight_unit")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            summary
                .get("blocked_stacks")
                .and_then(|v| v.get("unit"))
                .and_then(serde_json::Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
}

fn read_optional_json(path: &Path) -> io::Result<Option<serde_json::Value>> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|error| {
            invalid_data(format!("invalid JSON in '{}': {error}", path.display()))
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn parse_folded_line_exact(line: &str, line_number: usize) -> io::Result<(&str, u64)> {
    let (stack, raw_weight) = line.rsplit_once(' ').ok_or_else(|| {
        invalid_data(format!(
            "line {line_number}: expected '<stack> <integer weight>'"
        ))
    })?;
    if stack.is_empty() {
        return Err(invalid_data(format!(
            "line {line_number}: empty stack before weight"
        )));
    }
    if raw_weight.is_empty() || !raw_weight.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_data(format!(
            "line {line_number}: invalid integer weight '{raw_weight}'"
        )));
    }
    let weight = raw_weight.parse::<u64>().map_err(|error| {
        invalid_data(format!(
            "line {line_number}: invalid weight '{raw_weight}': {error}"
        ))
    })?;
    Ok((stack, weight))
}

fn u128_as_f64(value: u128) -> f64 {
    const TWO_POW_32: f64 = 4_294_967_296.0;
    const TWO_POW_64: f64 = TWO_POW_32 * TWO_POW_32;
    let high = u64::try_from(value >> 64).expect("upper 64 bits");
    let low = u64::try_from(value & u128::from(u64::MAX)).expect("lower 64 bits");
    count_as_f64(high).mul_add(TWO_POW_64, count_as_f64(low))
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
