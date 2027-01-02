use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use crate::artifacts::{self, ArtifactLayout};
use crate::flamegraph::analysis::{
    CategoryRule, FlamegraphCategory, FlamegraphDelta, FlamegraphEntry, FlamegraphProfile,
    ParsedSvgLane, build_categories, count_as_f64, count_entries, parse_report_lane_with_metadata,
    syscall_name, top_entries,
};
use crate::folded::{deannotate, printable_field, task_frame_text};
use crate::summary::rayon_views;

pub const PROFILE_REPORT_SCHEMA_VERSION: u32 = 1;
pub const UNKNOWN_VALUE: &str = "unknown";
pub const MAX_CALLERS_REPORT_ROWS: usize = 10_000;

const FOLDED_LANE_FILES: &[(&str, &str)] = &[
    ("beam_samples", "stacks.beam.samples.folded"),
    ("beam_reductions", "stacks.beam.reductions.folded"),
    ("stitched_os_threads", artifacts::STACKS_STITCHED_FOLDED),
    ("os_threads", artifacts::STACKS_FOLDED),
    ("tasks_busy", artifacts::STACKS_TASKS_BUSY_FOLDED),
    ("tasks_scheduled", artifacts::STACKS_TASKS_SCHEDULED_FOLDED),
    (
        rayon_views::LANE_RAYON_WORKERS,
        rayon_views::STACKS_RAYON_WORKERS_FOLDED,
    ),
    (
        rayon_views::LANE_RAYON_QUEUE,
        rayon_views::STACKS_RAYON_QUEUE_FOLDED,
    ),
    (
        rayon_views::LANE_RAYON_CRITICAL,
        rayon_views::STACKS_RAYON_CRITICAL_FOLDED,
    ),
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrameNormalization {
    Standalone,
    TaskLane,
    StitchedLane,
    WorkerLane,
}

impl FrameNormalization {
    fn from_source(source: &AnalysisSource) -> Self {
        if rayon_views::uses_worker_frame_normalization(
            source.lane.as_deref(),
            source.scope.as_deref(),
        ) {
            return Self::WorkerLane;
        }
        if rayon_views::uses_task_frame_normalization(
            source.lane.as_deref(),
            source.scope.as_deref(),
        ) {
            return Self::TaskLane;
        }
        match source.lane.as_deref() {
            Some("tasks_busy" | "tasks_scheduled") => Self::TaskLane,
            Some("stitched_os_threads") => Self::StitchedLane,
            _ if matches!(
                source.scope.as_deref(),
                Some("tasks_busy" | "tasks_scheduled")
            ) =>
            {
                Self::TaskLane
            }
            _ if source.scope.as_deref() == Some("stitched_os_threads") => Self::StitchedLane,
            _ => Self::Standalone,
        }
    }

    fn normalize(self, raw_frame: &str) -> Cow<'_, str> {
        match self {
            // Apply annotation stripping consistently with render_flamegraph_from_str
            // while keeping %3B/%25 escaping literal for unknown standalone sources.
            Self::Standalone => Cow::Borrowed(deannotate(raw_frame)),
            Self::TaskLane => Cow::Owned(task_frame_text(raw_frame)),
            Self::StitchedLane => {
                if raw_frame.starts_with("[task] ") {
                    Cow::Owned(task_frame_text(raw_frame))
                } else {
                    Cow::Borrowed(deannotate(raw_frame))
                }
            }
            Self::WorkerLane => {
                if let Some(rest) = raw_frame.strip_prefix(rayon_views::WORKER_FRAME_PREFIX) {
                    Cow::Owned(format!(
                        "{}{}",
                        rayon_views::WORKER_FRAME_PREFIX,
                        task_frame_text(rest)
                    ))
                } else {
                    Cow::Borrowed(deannotate(raw_frame))
                }
            }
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
    /// Physical measurement quantity (for example `"cpu_time"`, `"offcpu_time"`,
    /// `"task_busy_time"`, `"task_scheduled_time"`, `"stitched_blocked_time"`),
    /// or `"unknown"` when unspecified.
    pub quantity: String,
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
            quantity: UNKNOWN_VALUE.to_owned(),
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
    /// `Some(true)` when symbolization is declared enabled, `Some(false)` when
    /// explicitly disabled, and `None` when the source provides no evidence.
    pub has_symbols: Option<bool>,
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
            has_symbols: None,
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
            has_symbols: None,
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
    /// Maximum call-stack depth observed.
    pub max_depth: usize,
}

/// Direct caller aggregated across stacks containing a matched target symbol.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallerEntry {
    pub name: String,
    pub samples: u64,
    pub percent: f64,
    pub percent_of_matched: f64,
}

/// Full root-to-target call path aggregated across matched stacks.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallPathEntry {
    pub path: String,
    pub samples: u64,
    pub percent: f64,
    pub percent_of_matched: f64,
}

/// Structured callers and call-path attribution report built from folded stacks
/// or reconstructed visible intervals of a legacy SVG.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallersAnalysis {
    pub schema_version: u32,
    pub source: AnalysisSource,
    pub capabilities: AnalysisCapabilities,
    pub warnings: Vec<String>,
    pub pattern: String,
    pub self_only: bool,
    /// Full profile denominator in `source.unit`.
    pub total_samples: u64,
    /// Total matched weight in `source.unit` (each matching stack counted once).
    pub matched_samples: u64,
    pub matched_percent: f64,
    pub matched_symbols: Vec<FlamegraphEntry>,
    pub direct_callers: Vec<CallerEntry>,
    pub call_paths: Vec<CallPathEntry>,
    pub total_direct_callers: usize,
    pub total_call_paths: usize,
    pub truncated: bool,
}

/// Structured, source-agnostic analysis profile built directly from recorded
/// stacks before rendering, or from a legacy SVG fallback with fidelity caveats.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProfileAnalysis {
    pub schema_version: u32,
    pub source: AnalysisSource,
    pub capabilities: AnalysisCapabilities,
    pub warnings: Vec<String>,
    /// Exact recursion metrics from folded stacks; `None` for legacy SVG imports
    /// because pruned SVGs cannot prove recursion was absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recursion: Option<ProfileRecursionSummary>,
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
    /// Automatically detected native Rayon sampled work and worker imbalance.
    /// Omitted for non-Rayon profiles, legacy SVGs, and non-CPU lanes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rayon: Option<crate::summary::rayon::RayonProfileSummary>,
}

impl ProfileAnalysis {
    #[must_use]
    pub(crate) fn from_legacy_svg(parsed: ParsedSvgLane, path: &Path) -> Self {
        let unit = parsed
            .unit
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| UNKNOWN_VALUE.to_owned());
        let mut warnings = vec![
            "legacy SVG fallback: analysis ran on rendered SVG instead of recorded folded stacks"
                .to_owned(),
            "SVG min_width pruning may omit narrow frames and reassign their self weight to visible ancestors"
                .to_owned(),
            "SVG import lacks exact recursion counts, sample order, timestamps, allocation lifetimes, scheduling waits, and recorder loss metadata"
                .to_owned(),
        ];
        if unit == UNKNOWN_VALUE {
            warnings
                .push("unit is unspecified; SVG title labels may be scaled or rounded".to_owned());
        }
        let quantity = match parsed.lane.as_deref().or(parsed.scope.as_deref()) {
            Some("tasks_busy") => "task_busy_time",
            Some("tasks_scheduled") => "task_scheduled_wait",
            Some("stitched_os_threads") => "stitched_blocked_time",
            _ => UNKNOWN_VALUE,
        };
        let profile = parsed.profile;
        Self {
            schema_version: PROFILE_REPORT_SCHEMA_VERSION,
            source: AnalysisSource {
                kind: AnalysisSourceKind::LegacySvg,
                path: path.display().to_string(),
                lane: parsed.lane,
                scope: parsed.scope,
                quantity: quantity.to_owned(),
                unit,
                count_basis: "legacy_svg_ranges".to_owned(),
                event_kind: UNKNOWN_VALUE.to_owned(),
            },
            capabilities: AnalysisCapabilities::legacy_svg(),
            warnings,
            recursion: None,
            total_samples: profile.total_samples,
            inclusive: profile.inclusive,
            raw_depth_inclusive: None,
            self_samples: profile.self_samples,
            categories: profile.categories,
            syscalls: profile.syscalls,
            any_syscall_samples: profile.any_syscall_samples,
            rayon: None,
        }
    }

    pub fn recategorize(&mut self, rules: &[CategoryRule], limit: usize, min_percent: f64) {
        self.categories = build_categories(
            &self.self_samples,
            &self.inclusive,
            self.total_samples,
            rules,
            limit,
            min_percent,
        );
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
    normalization: FrameNormalization,
    total_samples: u64,
    any_syscall_samples: u64,
    max_depth: usize,
    recursive_entries: usize,
    recursive_symbols: BTreeSet<Cow<'a, str>>,
    inclusive_counts: BTreeMap<Cow<'a, str>, u64>,
    raw_depth_counts: BTreeMap<Cow<'a, str>, u128>,
    self_counts: BTreeMap<Cow<'a, str>, u64>,
    syscall_counts: BTreeMap<String, u64>,
    seen_frames: FxHashSet<Cow<'a, str>>,
    seen_syscalls: FxHashSet<String>,
}

impl<'a> FoldedAccumulator<'a> {
    fn new(normalization: FrameNormalization) -> Self {
        Self {
            normalization,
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

        for raw_frame in stack.split(';') {
            if raw_frame.is_empty() {
                return Err(invalid_data(format!(
                    "line {line_number}: empty frame in stack"
                )));
            }
            let frame = self.normalization.normalize(raw_frame);
            if frame.is_empty() {
                return Err(invalid_data(format!(
                    "line {line_number}: empty frame in stack after normalization"
                )));
            }
            depth += 1;
            leaf = Some(frame.clone());
            let raw_entry = self.raw_depth_counts.entry(frame.clone()).or_insert(0);
            *raw_entry = raw_entry
                .checked_add(u128::from(weight))
                .ok_or_else(|| invalid_data("raw-depth inclusive weight overflow"))?;

            if self.seen_frames.insert(frame.clone()) {
                let entry = self.inclusive_counts.entry(frame.clone()).or_insert(0);
                *entry = entry
                    .checked_add(weight)
                    .ok_or_else(|| invalid_data("inclusive weight overflow"))?;
            } else {
                line_recursive = true;
                self.recursive_symbols.insert(frame.clone());
            }

            if let Some(syscall) = syscall_name(&frame) {
                line_has_syscall = true;
                if self.seen_syscalls.insert(syscall.to_owned()) {
                    let entry = self.syscall_counts.entry(syscall.to_owned()).or_insert(0);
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
/// Rejects malformed lines, empty frame segments, non-integer or overflowing
/// weights, empty input, and zero total weight.
pub fn analyze_folded_stacks(
    folded: &str,
    source: AnalysisSource,
    capabilities: AnalysisCapabilities,
) -> io::Result<ProfileAnalysis> {
    let normalization = FrameNormalization::from_source(&source);
    analyze_folded_stacks_inner(folded, source, capabilities, normalization, Vec::new())
}

fn analyze_folded_stacks_inner(
    folded: &str,
    source: AnalysisSource,
    capabilities: AnalysisCapabilities,
    normalization: FrameNormalization,
    mut warnings: Vec<String>,
) -> io::Result<ProfileAnalysis> {
    let mut acc = FoldedAccumulator::new(normalization);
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

    let inclusive = count_entries(
        acc.inclusive_counts
            .iter()
            .map(|(k, &v)| (k.as_ref(), v))
            .collect(),
        acc.total_samples,
    );
    let self_samples = count_entries(
        acc.self_counts
            .iter()
            .map(|(k, &v)| (k.as_ref(), v))
            .collect(),
        acc.total_samples,
    );
    let syscalls = count_entries(
        acc.syscall_counts
            .iter()
            .map(|(k, &v)| (k.as_str(), v))
            .collect(),
        acc.total_samples,
    );
    let mut raw_depth_inclusive = acc
        .raw_depth_counts
        .into_iter()
        .filter(|(_, samples)| *samples > 0)
        .map(|(name, samples)| RawDepthEntry {
            name: name.into_owned(),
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

    if source.unit == UNKNOWN_VALUE && warnings.is_empty() {
        warnings.push(
            "unit is unspecified; folded stacks do not declare a measurement unit".to_owned(),
        );
    }

    let rayon = should_analyze_rayon(&source)
        .then(|| crate::summary::rayon::summarize_folded_rayon(folded))
        .flatten();
    let mut analysis = ProfileAnalysis {
        schema_version: PROFILE_REPORT_SCHEMA_VERSION,
        source,
        capabilities,
        warnings,
        recursion: Some(ProfileRecursionSummary {
            recursive_entries: acc.recursive_entries,
            recursive_symbols: acc.recursive_symbols.len(),
            max_depth: acc.max_depth,
        }),
        total_samples: acc.total_samples,
        inclusive,
        raw_depth_inclusive: Some(raw_depth_inclusive),
        self_samples,
        categories: Vec::new(),
        syscalls,
        any_syscall_samples: acc.any_syscall_samples,
        rayon,
    };
    analysis.recategorize(&[], 0, 0.0);
    Ok(analysis)
}

struct CallersAccumulator {
    pattern_lower: String,
    is_beam: bool,
    self_only: bool,
    total_samples: u64,
    matched_samples: u64,
    matched_symbols: BTreeMap<String, u64>,
    direct_callers: BTreeMap<String, u64>,
    frame_intern: rustc_hash::FxHashMap<String, u32>,
    frame_names: Vec<String>,
    path_nodes: Vec<(Option<usize>, u32)>,
    path_children: rustc_hash::FxHashMap<(Option<usize>, u32), usize>,
    call_paths: rustc_hash::FxHashMap<usize, u64>,
    seen_symbols: FxHashSet<String>,
    seen_callers: FxHashSet<String>,
    seen_paths: FxHashSet<usize>,
}

impl CallersAccumulator {
    fn new(pattern: &str, is_beam: bool, self_only: bool) -> Self {
        Self {
            pattern_lower: pattern.to_lowercase(),
            is_beam,
            self_only,
            total_samples: 0,
            matched_samples: 0,
            matched_symbols: BTreeMap::new(),
            direct_callers: BTreeMap::new(),
            frame_intern: rustc_hash::FxHashMap::default(),
            frame_names: Vec::new(),
            path_nodes: Vec::new(),
            path_children: rustc_hash::FxHashMap::default(),
            call_paths: rustc_hash::FxHashMap::default(),
            seen_symbols: FxHashSet::default(),
            seen_callers: FxHashSet::default(),
            seen_paths: FxHashSet::default(),
        }
    }

    fn intern_frame(&mut self, frame: &str) -> u32 {
        if let Some(&id) = self.frame_intern.get(frame) {
            return id;
        }
        let id = u32::try_from(self.frame_names.len()).unwrap_or(u32::MAX);
        self.frame_names.push(frame.to_owned());
        self.frame_intern.insert(frame.to_owned(), id);
        id
    }

    fn intern_path_child(&mut self, parent: Option<usize>, frame_id: u32) -> usize {
        if let Some(&node) = self.path_children.get(&(parent, frame_id)) {
            return node;
        }
        let node = self.path_nodes.len();
        self.path_nodes.push((parent, frame_id));
        self.path_children.insert((parent, frame_id), node);
        node
    }

    fn materialize_path(&self, mut node: usize) -> String {
        let mut ids = Vec::new();
        loop {
            let (parent, frame_id) = self.path_nodes[node];
            ids.push(frame_id);
            match parent {
                Some(prev) => node = prev,
                None => break,
            }
        }
        ids.reverse();
        let mut path = String::new();
        for (pos, id) in ids.into_iter().enumerate() {
            if pos > 0 {
                path.push(';');
            }
            path.push_str(&self.frame_names[id as usize]);
        }
        path
    }

    fn compute_lex_ranks(&self) -> Vec<u32> {
        let n = self.path_nodes.len();
        let mut roots = Vec::new();
        let mut children: Vec<Vec<(u32, usize)>> = vec![Vec::new(); n];
        for (node, &(parent, frame_id)) in self.path_nodes.iter().enumerate() {
            match parent {
                Some(p) => children[p].push((frame_id, node)),
                None => roots.push((frame_id, node)),
            }
        }
        let cmp = |left: &(u32, usize), right: &(u32, usize)| {
            self.frame_names[left.0 as usize].cmp(&self.frame_names[right.0 as usize])
        };
        roots.sort_by(cmp);
        for list in &mut children {
            list.sort_by(cmp);
        }
        let mut ranks = vec![0_u32; n];
        let mut stack: Vec<usize> = roots.into_iter().rev().map(|(_, node)| node).collect();
        let mut next_rank = 0_u32;
        while let Some(node) = stack.pop() {
            ranks[node] = next_rank;
            next_rank = next_rank.saturating_add(1);
            for &(_, child) in children[node].iter().rev() {
                stack.push(child);
            }
        }
        ranks
    }

    fn frame_matches(&self, frame: &str) -> bool {
        if frame.to_lowercase().contains(&self.pattern_lower) {
            return true;
        }
        if self.is_beam {
            let parsed = crate::beam::symbols::parse_beam_symbol(frame, &[]);
            if parsed.display.to_lowercase().contains(&self.pattern_lower) {
                return true;
            }
        }
        false
    }

    fn record_frames(&mut self, frames: &[Cow<'_, str>], weight: u64) -> io::Result<()> {
        self.total_samples = self
            .total_samples
            .checked_add(weight)
            .ok_or_else(|| invalid_data("total sample weight overflow"))?;
        if frames.is_empty() {
            return Ok(());
        }

        self.seen_symbols.clear();
        self.seen_callers.clear();
        self.seen_paths.clear();

        let range = if self.self_only {
            (frames.len() - 1)..frames.len()
        } else {
            0..frames.len()
        };

        let mut stack_matched = false;
        let mut built_len = 0_usize;
        let mut current_node: Option<usize> = None;
        for index in range {
            let frame = frames[index].as_ref();
            if !self.frame_matches(frame) {
                continue;
            }
            stack_matched = true;
            if self.seen_symbols.insert(frame.to_owned()) {
                let entry = self.matched_symbols.entry(frame.to_owned()).or_insert(0);
                *entry = entry
                    .checked_add(weight)
                    .ok_or_else(|| invalid_data("matched symbol weight overflow"))?;
            }
            let caller = if index == 0 {
                "[root]"
            } else {
                frames[index - 1].as_ref()
            };
            if self.seen_callers.insert(caller.to_owned()) {
                let entry = self.direct_callers.entry(caller.to_owned()).or_insert(0);
                *entry = entry
                    .checked_add(weight)
                    .ok_or_else(|| invalid_data("direct caller weight overflow"))?;
            }
            while built_len <= index {
                let frame_id = self.intern_frame(frames[built_len].as_ref());
                current_node = Some(self.intern_path_child(current_node, frame_id));
                built_len += 1;
            }
            if let Some(node_id) = current_node
                && self.seen_paths.insert(node_id)
            {
                let entry = self.call_paths.entry(node_id).or_insert(0);
                *entry = entry
                    .checked_add(weight)
                    .ok_or_else(|| invalid_data("call path weight overflow"))?;
            }
        }

        if stack_matched {
            self.matched_samples = self
                .matched_samples
                .checked_add(weight)
                .ok_or_else(|| invalid_data("matched sample weight overflow"))?;
        }
        Ok(())
    }

    fn finish(
        self,
        source: AnalysisSource,
        capabilities: AnalysisCapabilities,
        mut warnings: Vec<String>,
        pattern: &str,
        limit: usize,
        min_percent: f64,
    ) -> io::Result<CallersAnalysis> {
        if self.total_samples == 0 {
            return Err(invalid_data("folded stacks contain no non-zero weights"));
        }
        if source.unit == UNKNOWN_VALUE && warnings.is_empty() {
            warnings.push(
                "unit is unspecified; folded stacks do not declare a measurement unit".to_owned(),
            );
        }
        let capped_limit = limit.min(MAX_CALLERS_REPORT_ROWS);
        let total = self.total_samples;
        let matched = self.matched_samples;
        let pct_total = |samples: u64| count_as_f64(samples) / count_as_f64(total) * 100.0;
        let pct_matched = |samples: u64| {
            if matched == 0 {
                0.0
            } else {
                count_as_f64(samples) / count_as_f64(matched) * 100.0
            }
        };

        let mut matched_symbols = count_entries(
            self.matched_symbols
                .iter()
                .map(|(k, &v)| (k.as_str(), v))
                .collect(),
            total,
        );
        matched_symbols.retain(|entry| entry.percent >= min_percent);
        let symbols_truncated = matched_symbols.len() > capped_limit;
        matched_symbols.truncate(capped_limit);

        let lex_ranks = self.compute_lex_ranks();
        let mut eligible_paths = self
            .call_paths
            .iter()
            .filter(|(_, samples)| **samples > 0)
            .filter(|(_, samples)| pct_total(**samples) >= min_percent)
            .map(|(&node_id, &samples)| (node_id, samples))
            .collect::<Vec<_>>();
        eligible_paths.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| lex_ranks[left.0].cmp(&lex_ranks[right.0]))
        });
        let total_call_paths = eligible_paths.len();
        let paths_truncated = total_call_paths > capped_limit;
        eligible_paths.truncate(capped_limit);
        let call_paths = eligible_paths
            .into_iter()
            .map(|(node_id, samples)| CallPathEntry {
                path: self.materialize_path(node_id),
                samples,
                percent: pct_total(samples),
                percent_of_matched: pct_matched(samples),
            })
            .collect::<Vec<_>>();

        let mut direct_callers = self
            .direct_callers
            .into_iter()
            .filter(|(_, samples)| *samples > 0)
            .map(|(name, samples)| CallerEntry {
                name,
                samples,
                percent: pct_total(samples),
                percent_of_matched: pct_matched(samples),
            })
            .filter(|entry| entry.percent >= min_percent)
            .collect::<Vec<_>>();
        direct_callers.sort_by(|left, right| {
            right
                .samples
                .cmp(&left.samples)
                .then_with(|| left.name.cmp(&right.name))
        });
        let total_direct_callers = direct_callers.len();
        let callers_truncated = total_direct_callers > capped_limit;
        direct_callers.truncate(capped_limit);

        Ok(CallersAnalysis {
            schema_version: PROFILE_REPORT_SCHEMA_VERSION,
            source,
            capabilities,
            warnings,
            pattern: pattern.to_owned(),
            self_only: self.self_only,
            total_samples: total,
            matched_samples: matched,
            matched_percent: pct_total(matched),
            matched_symbols,
            direct_callers,
            call_paths,
            total_direct_callers,
            total_call_paths,
            truncated: symbols_truncated || callers_truncated || paths_truncated,
        })
    }
}

/// Aggregates direct callers and full call-path weights for symbols matching
/// `pattern` from folded stack text while preserving units and total denominator.
///
/// # Errors
///
/// Rejects malformed lines, empty frame segments, non-integer or overflowing
/// weights, empty input, and zero total weight.
pub fn analyze_callers_folded(
    folded: &str,
    source: AnalysisSource,
    capabilities: AnalysisCapabilities,
    pattern: &str,
    self_only: bool,
    limit: usize,
    min_percent: f64,
) -> io::Result<CallersAnalysis> {
    let normalization = FrameNormalization::from_source(&source);
    analyze_callers_folded_inner(
        folded,
        source,
        capabilities,
        normalization,
        Vec::new(),
        pattern,
        self_only,
        limit,
        min_percent,
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_callers_folded_inner(
    folded: &str,
    source: AnalysisSource,
    capabilities: AnalysisCapabilities,
    normalization: FrameNormalization,
    warnings: Vec<String>,
    pattern: &str,
    self_only: bool,
    limit: usize,
    min_percent: f64,
) -> io::Result<CallersAnalysis> {
    let is_beam = source.scope.as_deref() == Some("beam");
    let mut acc = CallersAccumulator::new(pattern, is_beam, self_only);
    let mut normalized_frames = Vec::new();
    for (line_number, raw_line) in folded.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("# ") {
            continue;
        }
        let (stack, weight) = parse_folded_line_exact(line, line_number + 1)?;
        if weight == 0 {
            continue;
        }
        normalized_frames.clear();
        for raw_frame in stack.split(';') {
            if raw_frame.is_empty() {
                return Err(invalid_data(format!(
                    "line {}: empty frame in stack",
                    line_number + 1
                )));
            }
            let frame = normalization.normalize(raw_frame);
            if frame.is_empty() {
                return Err(invalid_data(format!(
                    "line {}: empty frame in stack after normalization",
                    line_number + 1
                )));
            }
            normalized_frames.push(frame);
        }
        acc.record_frames(&normalized_frames, weight)?;
    }
    acc.finish(source, capabilities, warnings, pattern, limit, min_percent)
}

/// Resolves an input path (run directory, folded file, BEAM lane, or legacy SVG)
/// and aggregates direct callers and full call paths for symbols matching `pattern`.
///
/// # Errors
///
/// Returns an error when resolution, provenance verification, reading, or parsing fails.
pub fn analyze_callers_input(
    input: &Path,
    lane: Option<&str>,
    pattern: &str,
    self_only: bool,
    limit: usize,
    min_percent: f64,
) -> io::Result<CallersAnalysis> {
    match resolve_analysis_input(input, lane)? {
        ResolvedAnalysisInput::FoldedStacks {
            path,
            source,
            capabilities,
            warnings,
        } => {
            let folded_raw = std::fs::read_to_string(&path)?;
            let folded = rayon_views::filter_folded_for_lane(
                &folded_raw,
                source.lane.as_deref(),
                &source.path,
            )?;
            let normalization = FrameNormalization::from_source(&source);
            analyze_callers_folded_inner(
                &folded,
                source,
                capabilities,
                normalization,
                warnings,
                pattern,
                self_only,
                limit,
                min_percent,
            )
        }
        ResolvedAnalysisInput::LegacySvg { path, lane } => {
            let svg = std::fs::read_to_string(&path)?;
            let parsed = parse_report_lane_with_metadata(&svg, lane.as_deref())?;
            let lane_id = parsed.lane.clone();
            let base = ProfileAnalysis::from_legacy_svg(parsed, &path);
            let fragment = extract_svg_lane_fragment(&svg, lane_id.as_deref())?;
            analyze_callers_svg_fragment(
                fragment,
                base.source,
                base.capabilities,
                base.warnings,
                pattern,
                self_only,
                limit,
                min_percent,
            )
        }
    }
}

struct SvgFrameSpan {
    name: String,
    start: u64,
    end: u64,
    y: f64,
}

#[derive(Default)]
struct SvgContainer {
    frame: bool,
    title: Option<String>,
}

fn svg_attribute(
    element: &quick_xml::events::BytesStart<'_>,
    name: &str,
) -> io::Result<Option<String>> {
    element
        .try_get_attribute(name)
        .map_err(invalid_data)?
        .map(|attr| {
            attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(Cow::into_owned)
                .map_err(invalid_data)
        })
        .transpose()
}

fn extract_svg_lane_fragment<'a>(svg: &'a str, lane_id: Option<&str>) -> io::Result<&'a str> {
    let Some(requested) = lane_id else {
        return Ok(svg);
    };
    let mut reader = quick_xml::Reader::from_str(svg);
    loop {
        let start = reader.buffer_position();
        match reader.read_event().map_err(invalid_data)? {
            quick_xml::events::Event::Start(element) if element.name().as_ref() == "svg" => {
                let Some(id) = svg_attribute(&element, "data-lane-id")? else {
                    continue;
                };
                reader.read_to_end(element.name()).map_err(invalid_data)?;
                if id == requested {
                    let range = usize::try_from(start).map_err(invalid_data)?
                        ..usize::try_from(reader.buffer_position()).map_err(invalid_data)?;
                    return Ok(&svg[range]);
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    Err(invalid_data(format!(
        "lane '{}' was not found in SVG",
        printable_field(requested)
    )))
}

fn read_svg_frame_spans(svg: &str) -> io::Result<(Vec<SvgFrameSpan>, Option<u64>)> {
    use quick_xml::events::Event;

    let mut reader = quick_xml::Reader::from_str(svg);
    let mut containers = Vec::<SvgContainer>::new();
    let mut frames = Vec::new();
    let mut total = None;
    loop {
        match reader.read_event().map_err(invalid_data)? {
            Event::Start(element) if element.name().as_ref() == "title" => {
                let text = reader.read_text(element.name()).map_err(invalid_data)?;
                let text = quick_xml::escape::unescape(text.as_ref()).map_err(invalid_data)?;
                if let Some(container) = containers.last_mut().filter(|c| c.frame)
                    && let Some((name, metadata)) = text.rsplit_once(" (")
                    && !name.is_empty()
                    && metadata.ends_with(')')
                    && metadata.contains('%')
                {
                    container.title = Some(name.to_owned());
                }
            }
            event @ (Event::Start(_) | Event::Empty(_)) => {
                let empty = matches!(event, Event::Empty(_));
                let (Event::Start(element) | Event::Empty(element)) = event else {
                    unreachable!()
                };
                if element.name().as_ref() == "svg"
                    && let Some(value) = svg_attribute(&element, "total_samples")?
                {
                    let value = value.parse().map_err(invalid_data)?;
                    total = Some(value);
                }
                if element.name().as_ref() == "rect"
                    && let Some(name) = containers.last_mut().and_then(|c| c.title.take())
                {
                    let start = svg_attribute(&element, "fg:x")?
                        .ok_or_else(|| invalid_data("missing fg:x in SVG"))?
                        .parse::<u64>()
                        .map_err(invalid_data)?;
                    let width = svg_attribute(&element, "fg:w")?
                        .ok_or_else(|| invalid_data("missing fg:w in SVG"))?
                        .parse::<u64>()
                        .map_err(invalid_data)?;
                    let y = svg_attribute(&element, "y")?
                        .ok_or_else(|| invalid_data("missing y in SVG"))?
                        .parse::<f64>()
                        .map_err(invalid_data)?;
                    if !y.is_finite() {
                        return Err(invalid_data("invalid frame y coordinate"));
                    }
                    let end = start
                        .checked_add(width)
                        .ok_or_else(|| invalid_data("sample range overflow"))?;
                    frames.push(SvgFrameSpan {
                        name,
                        start,
                        end,
                        y,
                    });
                }
                if !empty {
                    containers.push(SvgContainer {
                        frame: matches!(element.name().as_ref(), "g" | "a"),
                        title: None,
                    });
                }
            }
            Event::End(_) => {
                containers.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((frames, total))
}

#[allow(clippy::too_many_arguments)]
fn analyze_callers_svg_fragment(
    svg: &str,
    source: AnalysisSource,
    capabilities: AnalysisCapabilities,
    warnings: Vec<String>,
    pattern: &str,
    self_only: bool,
    limit: usize,
    min_percent: f64,
) -> io::Result<CallersAnalysis> {
    let (mut frames, declared_total) = read_svg_frame_spans(svg)?;
    let root_index = frames
        .iter()
        .position(|frame| {
            frame.name == "all"
                && frame.start == 0
                && declared_total.is_none_or(|total| frame.end == total)
        })
        .ok_or_else(|| invalid_data("missing Inferno aggregate frame and sample ranges"))?;
    let root = frames.remove(root_index);
    let total_samples = declared_total.unwrap_or(root.end);
    if total_samples == 0 {
        return Err(invalid_data("empty flamegraph"));
    }
    let inverted = frames.iter().any(|frame| frame.y > root.y);

    let mut order = (0..frames.len()).collect::<Vec<_>>();
    order.sort_by(|&left, &right| {
        let ord = frames[left].y.total_cmp(&frames[right].y);
        if inverted { ord } else { ord.reverse() }
    });
    let mut events = Vec::with_capacity(frames.len() * 2);
    for (depth, &index) in order.iter().enumerate() {
        let frame = &frames[index];
        if frame.start < frame.end {
            events.push((frame.start, true, depth));
            events.push((frame.end, false, depth));
        }
    }
    events.sort_unstable();

    let is_beam = source.scope.as_deref() == Some("beam");
    let mut acc = CallersAccumulator::new(pattern, is_beam, self_only);
    let mut active = BTreeSet::<usize>::new();
    let mut stack_buf = Vec::<Cow<'_, str>>::new();
    let mut previous = 0_u64;

    for (position, is_start, depth) in events {
        if position > previous {
            let weight = position - previous;
            stack_buf.clear();
            if active.is_empty() {
                stack_buf.push(Cow::Borrowed("[unattributed]"));
            } else {
                for &active_depth in &active {
                    stack_buf.push(Cow::Borrowed(frames[order[active_depth]].name.as_str()));
                }
            }
            acc.record_frames(&stack_buf, weight)?;
            previous = position;
        }
        if is_start {
            active.insert(depth);
        } else {
            active.remove(&depth);
        }
    }
    if previous < total_samples {
        stack_buf.clear();
        stack_buf.push(Cow::Borrowed("[unattributed]"));
        acc.record_frames(&stack_buf, total_samples - previous)?;
    }

    acc.finish(source, capabilities, warnings, pattern, limit, min_percent)
}

/// Renders a [`CallersAnalysis`] report as bounded JSON or sanitized text.
///
/// # Errors
///
/// Returns an error if JSON serialization fails.
pub fn render_callers_report(
    report: &CallersAnalysis,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(report).map(|mut text| {
            text.push('\n');
            text
        });
    }
    let unit_label = if report.source.unit == UNKNOWN_VALUE {
        if report.capabilities.is_legacy_svg_import {
            "sample units".to_owned()
        } else {
            "units (unit: unknown)".to_owned()
        }
    } else {
        printable_field(&report.source.unit)
    };
    let mode_label = if report.self_only {
        "self/leaf"
    } else {
        "inclusive"
    };
    let mut output = format!(
        "{} / {} {unit_label} ({:.2}%) matching '{}' [{mode_label}]\n",
        report.matched_samples,
        report.total_samples,
        report.matched_percent,
        printable_field(&report.pattern),
    );
    write_source_line(&mut output, &report.source);
    if report.matched_samples == 0 {
        let _ = writeln!(
            output,
            "No symbols match '{}'.",
            printable_field(&report.pattern)
        );
        return Ok(output);
    }
    if !report.matched_symbols.is_empty() {
        output.push_str("\nMatched symbols\n");
        render_entries_text(&mut output, &report.matched_symbols);
    }
    render_callers_sections(&mut output, report);
    Ok(output)
}

fn write_source_line(output: &mut String, source: &AnalysisSource) {
    let _ = write!(
        output,
        "Source: {} ({}) [quantity={}, unit={}, basis={}, event={}",
        source.kind.as_str(),
        printable_field(&source.path),
        printable_field(&source.quantity),
        printable_field(&source.unit),
        printable_field(&source.count_basis),
        printable_field(&source.event_kind),
    );
    if let Some(lane) = &source.lane {
        let _ = write!(output, ", lane={}", printable_field(lane));
    }
    if let Some(scope) = &source.scope {
        let _ = write!(output, ", scope={}", printable_field(scope));
    }
    output.push_str("]\n");
}

fn render_callers_sections(output: &mut String, report: &CallersAnalysis) {
    let caller_heading = if report.self_only {
        "Direct callers (exact leaf parent)"
    } else {
        "Direct callers (rows may overlap)"
    };
    let _ = writeln!(output, "\n{caller_heading}");
    if report.direct_callers.is_empty() {
        output.push_str("  (none after display filter)\n");
    } else {
        for caller in &report.direct_callers {
            let _ = writeln!(
                output,
                "{:>6.2}% ({:>6.2}% of match) {:>10}  {}",
                caller.percent,
                caller.percent_of_matched,
                caller.samples,
                printable_field(&caller.name)
            );
        }
        if report.total_direct_callers > report.direct_callers.len() {
            let _ = writeln!(
                output,
                "  ... showing {} of {} direct callers",
                report.direct_callers.len(),
                report.total_direct_callers
            );
        }
    }
    output.push_str("\nCall paths (root -> target)\n");
    if report.call_paths.is_empty() {
        output.push_str("  (none after display filter)\n");
    } else {
        for path in &report.call_paths {
            let _ = writeln!(
                output,
                "{:>6.2}% ({:>6.2}% of match) {:>10}  {}",
                path.percent,
                path.percent_of_matched,
                path.samples,
                printable_field(&path.path)
            );
        }
        if report.total_call_paths > report.call_paths.len() {
            let _ = writeln!(
                output,
                "  ... showing {} of {} call paths",
                report.call_paths.len(),
                report.total_call_paths
            );
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResolvedAnalysisInput {
    FoldedStacks {
        path: PathBuf,
        source: AnalysisSource,
        capabilities: AnalysisCapabilities,
        warnings: Vec<String>,
    },
    LegacySvg {
        path: PathBuf,
        lane: Option<String>,
    },
}

/// Resolves an analysis target, preferring recorded folded source stacks over
/// rendered SVGs and refusing to silently substitute an SVG for missing,
/// invalid, or malformed source input.
///
/// # Errors
///
/// Returns an error when the path does not exist or is invalid, metadata
/// declared in `run.json` is malformed or references missing or non-file folded
/// stack artifacts, multiple lanes require `--lane`, or the requested lane does
/// not exist.
pub fn resolve_analysis_input(
    input: &Path,
    lane: Option<&str>,
) -> io::Result<ResolvedAnalysisInput> {
    match std::fs::symlink_metadata(input) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::metadata(input).map_err(|error| {
                invalid_data(format!(
                    "symlink '{}' cannot be read: {error}",
                    input.display()
                ))
            })?;
            if target.is_dir() {
                resolve_directory_input(input, lane)
            } else {
                resolve_file_input(input, lane)
            }
        }
        Ok(meta) if meta.is_dir() => resolve_directory_input(input, lane),
        Ok(_) => resolve_file_input(input, lane),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("input '{}' does not exist", input.display()),
        )),
        Err(error) => Err(error),
    }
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
            warnings,
        } => {
            let folded_raw = std::fs::read_to_string(&path)?;
            let folded = rayon_views::filter_folded_for_lane(
                &folded_raw,
                source.lane.as_deref(),
                &source.path,
            )?;
            let normalization = FrameNormalization::from_source(&source);
            let mut analysis = analyze_folded_stacks_inner(
                &folded,
                source,
                capabilities,
                normalization,
                warnings,
            )?;
            if let Some(rayon) = &mut analysis.rayon
                && let Some(balance) = load_summary_rayon_worker_balance(input, &analysis.source)
            {
                crate::summary::rayon::merge_worker_balance(rayon, balance);
            }
            Ok(analysis)
        }
        ResolvedAnalysisInput::LegacySvg { path, lane } => {
            let svg = std::fs::read_to_string(&path)?;
            let parsed = parse_report_lane_with_metadata(&svg, lane.as_deref())?;
            Ok(ProfileAnalysis::from_legacy_svg(parsed, &path))
        }
    }
}

/// Rejects diffs across explicitly incompatible units, measurement quantities,
/// or scopes.
///
/// Comparisons where one or both sides report `"unknown"` unit/quantity or
/// `None` scope are permitted so standalone folded files and legacy SVGs can
/// still be compared without fabricating metadata.
///
/// # Errors
///
/// Returns `InvalidData` when both sides declare known units, quantities, or
/// scopes that do not match.
pub fn validate_diff_compatibility(
    before: &AnalysisSource,
    after: &AnalysisSource,
) -> io::Result<()> {
    if before.scope.as_deref() == Some("beam") || after.scope.as_deref() == Some("beam") {
        validate_beam_diff(before, after)?;
    }
    if before.unit != UNKNOWN_VALUE && after.unit != UNKNOWN_VALUE && before.unit != after.unit {
        return Err(invalid_data(format!(
            "cannot diff incompatible units: '{}' vs '{}'",
            printable_field(&before.unit),
            printable_field(&after.unit)
        )));
    }
    if before.quantity != UNKNOWN_VALUE
        && after.quantity != UNKNOWN_VALUE
        && before.quantity != after.quantity
    {
        return Err(invalid_data(format!(
            "cannot diff incompatible quantities: '{}' vs '{}'",
            printable_field(&before.quantity),
            printable_field(&after.quantity)
        )));
    }
    if let (Some(left), Some(right)) = (before.scope.as_deref(), after.scope.as_deref())
        && left != right
    {
        return Err(invalid_data(format!(
            "cannot diff incompatible scopes: '{}' vs '{}'",
            printable_field(left),
            printable_field(right)
        )));
    }
    Ok(())
}

/// Renders a full [`ProfileAnalysis`] report in JSON or human-readable text
/// derived from the exact same structured values.
///
/// External metadata and symbol names are sanitized to single printable lines
/// in text output; JSON output preserves exact raw values.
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
            "sample units".to_owned()
        } else {
            "units (unit: unknown)".to_owned()
        }
    } else {
        printable_field(&analysis.source.unit)
    };
    let mut output = format!("{} {unit_label}\n", analysis.total_samples);
    write_report_header(&mut output, analysis);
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
    if analysis
        .recursion
        .as_ref()
        .is_some_and(|r| r.recursive_entries > 0)
        && let Some(raw_depth) = &analysis.raw_depth_inclusive
    {
        output.push_str(
            "\nRaw-depth inclusive coverage (recursive occurrences counted separately)\n",
        );
        render_raw_depth_text(&mut output, raw_depth);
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
    if let Some(rayon) = &analysis.rayon {
        output.push('\n');
        output.push_str(&crate::summary::rayon::render_rayon_summary_text(
            rayon,
            &unit_label,
        ));
    }
    Ok(output)
}

fn write_report_header(output: &mut String, analysis: &ProfileAnalysis) {
    let _ = write!(
        output,
        "Source: {} ({}) [quantity={}, unit={}, basis={}, event={}",
        analysis.source.kind.as_str(),
        printable_field(&analysis.source.path),
        printable_field(&analysis.source.quantity),
        printable_field(&analysis.source.unit),
        printable_field(&analysis.source.count_basis),
        printable_field(&analysis.source.event_kind),
    );
    if let Some(lane) = &analysis.source.lane {
        let _ = write!(output, ", lane={}", printable_field(lane));
    }
    if let Some(scope) = &analysis.source.scope {
        let _ = write!(output, ", scope={}", printable_field(scope));
    }
    output.push_str("]\n");
    let _ = writeln!(
        output,
        "Capabilities: symbols={}, loss_metadata={}, sched_waits={}, async_tasks={}, timestamps={}, alloc_lifetimes={}, legacy_svg_import={}",
        match analysis.capabilities.has_symbols {
            Some(true) => "yes",
            Some(false) => "no",
            None => UNKNOWN_VALUE,
        },
        analysis.capabilities.has_loss_metadata,
        analysis.capabilities.has_sched_waits,
        analysis.capabilities.has_async_tasks,
        analysis.capabilities.has_timestamps,
        analysis.capabilities.has_alloc_lifetimes,
        analysis.capabilities.is_legacy_svg_import,
    );
    for warning in &analysis.warnings {
        let _ = writeln!(output, "Warning: {}", printable_field(warning));
    }
    if let Some(recursion) = &analysis.recursion {
        let _ = writeln!(
            output,
            "Recursion: {} recursive rows, {} recursive symbols, max depth {}",
            recursion.recursive_entries, recursion.recursive_symbols, recursion.max_depth
        );
    } else {
        output.push_str("Recursion: unavailable (legacy SVG import)\n");
    }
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
            printable_field(&delta.name)
        );
    }
    output
}

/// Explains an empty text-mode `top` listing without changing JSON output,
/// which stays `[]`.
///
/// Distinguishes a zero limit, a profile with no recorded entries, and entries
/// removed by the `--min-percent` display filter, naming the active filter and
/// a concrete remedy.
#[must_use]
pub fn empty_top_notice(limit: usize, min_percent: f64, total_entries: usize) -> String {
    if total_entries == 0 {
        return "No entries recorded in this profile.\n".to_owned();
    }
    if limit == 0 {
        return format!(
            "No entries shown: --limit 0 hides all {total_entries} entries (pass --limit N to show them).\n"
        );
    }
    if min_percent > 0.0 {
        return format!(
            "No entries shown: all {total_entries} entries are below --min-percent {min_percent} (try --min-percent 0 or a lower value).\n"
        );
    }
    format!("No entries shown (limit {limit}, min-percent {min_percent}).\n")
}

/// Explains an empty text-mode symbol search without changing JSON output,
/// which stays `[]`.
///
/// `pattern` is treated as external text and sanitized with
/// `printable_field`. Distinguishes no matching symbol, a zero limit, and
/// matches removed by the `--min-percent` display filter.
#[must_use]
pub fn empty_search_notice(
    pattern: &str,
    matches_before_filter: usize,
    limit: usize,
    min_percent: f64,
) -> String {
    if matches_before_filter == 0 {
        return format!("No symbols match '{}'.\n", printable_field(pattern));
    }
    if limit == 0 {
        return format!(
            "No symbols shown: --limit 0 hides all {matches_before_filter} matches (pass --limit N to show them).\n"
        );
    }
    if min_percent > 0.0 {
        return format!(
            "{matches_before_filter} matching symbols were filtered out by --min-percent {min_percent} (try --min-percent 0 or a lower value).\n"
        );
    }
    format!("No symbols shown (limit {limit}, min-percent {min_percent}).\n")
}

/// Explains an empty text-mode syscall listing without changing JSON output,
/// which stays `[]`.
///
/// Distinguishes a profile with no recognized syscall frames, a zero limit, and
/// recognized syscalls removed by the `--min-percent` display filter.
#[must_use]
pub fn empty_syscalls_notice(any_syscall_samples: u64, limit: usize, min_percent: f64) -> String {
    if any_syscall_samples == 0 {
        return "No recognized syscall frames were found in this profile.\n".to_owned();
    }
    if limit == 0 {
        return format!(
            "No syscalls shown: --limit 0 hides the {any_syscall_samples} weighted syscall samples (pass --limit N to show them).\n"
        );
    }
    if min_percent > 0.0 {
        return format!(
            "No syscalls shown: every syscall is below --min-percent {min_percent} (try --min-percent 0 or a lower value).\n"
        );
    }
    format!("No syscalls shown (limit {limit}, min-percent {min_percent}).\n")
}

/// Explains an empty text-mode profile diff without changing JSON output,
/// which stays `[]`.
///
/// Distinguishes identical profiles, a zero limit, and every delta falling
/// below the `--min-percent` display filter.
#[must_use]
pub fn empty_diff_notice(limit: usize, min_percent: f64, identical_profiles: bool) -> String {
    if identical_profiles {
        return "No differences: the two profiles are identical.\n".to_owned();
    }
    if limit == 0 {
        return "No differences shown: --limit 0 hides every change (pass --limit N to show them).\n"
            .to_owned();
    }
    if min_percent > 0.0 {
        return format!(
            "No differences shown: every change is below --min-percent {min_percent} (try --min-percent 0 or a lower value).\n"
        );
    }
    format!("No differences shown (limit {limit}, min-percent {min_percent}).\n")
}

fn render_entries_text(output: &mut String, entries: &[FlamegraphEntry]) {
    for entry in entries {
        let _ = writeln!(
            output,
            "{:>6.2}% {:>10}  {}",
            entry.percent,
            entry.samples,
            printable_field(&entry.name)
        );
    }
}

fn render_raw_depth_text(output: &mut String, entries: &[RawDepthEntry]) {
    for entry in entries {
        let _ = writeln!(
            output,
            "{:>6.2}% {:>10}  {}",
            entry.percent,
            entry.samples,
            printable_field(&entry.name)
        );
    }
}

fn render_categories_text(output: &mut String, categories: &[FlamegraphCategory]) {
    for category in categories {
        let _ = writeln!(
            output,
            "{:>6.2}%  {}",
            category.percent,
            printable_field(&category.name)
        );
        for entry in &category.inclusive_functions {
            let _ = writeln!(
                output,
                "    {:>6.2}% inclusive {:>10}  {}",
                entry.percent,
                entry.samples,
                printable_field(&entry.name)
            );
        }
    }
}

#[derive(Debug, Deserialize)]
struct RunManifestHeader {
    #[serde(default)]
    artifacts: Option<Vec<String>>,
    #[serde(default)]
    record_target: Option<String>,
    #[serde(default, rename = "actual_backend")]
    _actual_backend: Option<String>,
    #[serde(default, rename = "profile_kind")]
    _profile_kind: Option<String>,
}

enum PathKind {
    Missing,
    File,
}

fn inspect_source_path(path: &Path) -> io::Result<PathKind> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(PathKind::Missing),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::metadata(path).map_err(|error| {
            invalid_data(format!(
                "source symlink '{}' cannot be read: {error}",
                path.display()
            ))
        })?;
        if !target.is_file() {
            return Err(invalid_data(format!(
                "source symlink '{}' does not point to a regular file",
                path.display()
            )));
        }
        return Ok(PathKind::File);
    }
    if meta.is_file() {
        Ok(PathKind::File)
    } else {
        Err(invalid_data(format!(
            "source path '{}' is not a regular file",
            path.display()
        )))
    }
}

fn resolve_directory_input(dir: &Path, lane: Option<&str>) -> io::Result<ResolvedAnalysisInput> {
    let layout = ArtifactLayout::new(dir.to_path_buf());
    let run_json = read_optional_json(&layout.run_json())?;
    let manifest_header = match run_json.as_ref() {
        Some(value) => Some(validate_manifest_header(&layout.run_json(), value)?),
        None => None,
    };
    let (missing_declared, unrecognized_declared) =
        collect_declared_folded(dir, manifest_header.as_ref())?;

    let beam_join_ok = beam_lane_join_ok(dir, run_json.is_some());
    let mut available = Vec::new();
    for &(lane_id, file_name) in FOLDED_LANE_FILES {
        let nested = dir.join("beam").join(file_name);
        let path = if lane_id.starts_with("beam_")
            && nested.is_file()
            && !dir.join("beam").is_symlink()
            && beam_join_ok
        {
            nested
        } else {
            dir.join(file_name)
        };
        if matches!(inspect_source_path(&path)?, PathKind::File) {
            available.push((lane_id, file_name, path));
        }
    }

    if let Some(requested) = lane {
        if let Some(resolved) = resolve_requested_lane(
            dir,
            &layout,
            &available,
            requested,
            run_json.as_ref(),
            (&missing_declared, &unrecognized_declared),
        )? {
            return Ok(resolved);
        }
    } else {
        reject_declared_folded_errors(dir, &layout, &missing_declared, &unrecognized_declared)?;
        if !available.is_empty() {
            let is_dual = manifest_header
                .as_ref()
                .and_then(|h| h.record_target.as_deref())
                == Some("command_dual");
            let is_multi_lane = available.len() > 1 || is_dual;
            let default_os_with_workers = available.len() == 2
                && !is_dual
                && available.iter().any(|&(id, _, _)| id == "os_threads")
                && available
                    .iter()
                    .any(|&(id, _, _)| id == rayon_views::LANE_RAYON_WORKERS);
            let (lane_id, _, path) = if default_os_with_workers {
                available
                    .iter()
                    .find(|&&(id, _, _)| id == "os_threads")
                    .expect("os_threads presence checked")
            } else {
                select_folded_lane(dir, &available, None)?
            };
            let expose_lane =
                (is_multi_lane && !default_os_with_workers) || *lane_id != "os_threads";
            return build_folded_resolution(
                dir,
                &layout,
                path,
                expose_lane.then_some(*lane_id),
                lane_id,
                run_json.as_ref(),
            );
        }
    }

    if let Some(requested @ ("beam_samples" | "beam_reductions")) = lane {
        return Err(unknown_lane_error(dir, &available, requested));
    }
    let svg_path = layout.flamegraph_svg();
    if matches!(inspect_source_path(&svg_path)?, PathKind::File) {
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

fn reject_declared_folded_errors(
    dir: &Path,
    layout: &ArtifactLayout,
    missing: &[String],
    unrecognized: &[String],
) -> io::Result<()> {
    if !missing.is_empty() {
        return Err(missing_declared_error(dir, layout, missing));
    }
    if !unrecognized.is_empty() {
        return Err(unrecognized_declared_error(dir, layout, unrecognized));
    }
    Ok(())
}

fn resolve_requested_lane(
    dir: &Path,
    layout: &ArtifactLayout,
    available: &[(&'static str, &'static str, PathBuf)],
    requested: &str,
    run_json: Option<&serde_json::Value>,
    (missing_declared, unrecognized_declared): (&[String], &[String]),
) -> io::Result<Option<ResolvedAnalysisInput>> {
    if rayon_views::is_empty_worker_lane(requested) {
        return Err(invalid_data(
            "worker lane requires a non-empty worker ID after 'rayon_worker:'",
        ));
    }
    if let Some((lane_id, _, path)) = available.iter().find(|&&(id, _, _)| id == requested) {
        return build_folded_resolution(dir, layout, path, Some(*lane_id), lane_id, run_json)
            .map(Some);
    }
    let derived_base = if rayon_views::is_cpu_view_lane(requested) {
        Some(("os_threads", true))
    } else if rayon_views::requested_worker_id(requested).is_some() {
        Some((rayon_views::LANE_RAYON_WORKERS, false))
    } else {
        None
    };
    if let Some((base_lane, override_scope)) = derived_base
        && let Some((_, _, path)) = available.iter().find(|&&(id, _, _)| id == base_lane)
    {
        reject_declared_folded_errors(dir, layout, missing_declared, unrecognized_declared)?;
        let mut resolved =
            build_folded_resolution(dir, layout, path, Some(requested), base_lane, run_json)?;
        if override_scope {
            validate_rayon_cpu_view_source(dir, &resolved, requested)?;
            if let ResolvedAnalysisInput::FoldedStacks { source, .. } = &mut resolved {
                source.scope = Some(requested.to_owned());
            }
        }
        return Ok(Some(resolved));
    }
    reject_declared_folded_errors(dir, layout, missing_declared, unrecognized_declared)?;
    if !available.is_empty() {
        return Err(unknown_lane_error(dir, available, requested));
    }
    Ok(None)
}

fn build_folded_resolution(
    dir: &Path,
    layout: &ArtifactLayout,
    path: &Path,
    reported_lane: Option<&str>,
    lane_id: &str,
    run_json: Option<&serde_json::Value>,
) -> io::Result<ResolvedAnalysisInput> {
    let summary_json = read_optional_json(&layout.summary_json())?;
    let (source, capabilities, warnings) = build_dir_metadata(
        dir,
        path,
        reported_lane,
        lane_id,
        run_json,
        summary_json.as_ref(),
    )?;
    Ok(ResolvedAnalysisInput::FoldedStacks {
        path: path.to_path_buf(),
        source,
        capabilities,
        warnings,
    })
}

fn validate_manifest_header(
    path: &Path,
    value: &serde_json::Value,
) -> io::Result<RunManifestHeader> {
    if value
        .get("artifacts")
        .is_some_and(serde_json::Value::is_null)
    {
        return Err(invalid_data(format!(
            "invalid manifest metadata in '{}': 'artifacts' must be an array of paths, not null",
            printable_field(&path.display().to_string())
        )));
    }
    let header = serde_json::from_value::<RunManifestHeader>(value.clone()).map_err(|error| {
        invalid_data(format!(
            "invalid manifest metadata in '{}': {}",
            printable_field(&path.display().to_string()),
            printable_field(&error.to_string())
        ))
    })?;
    if let Some(entries) = &header.artifacts {
        for raw in entries {
            if raw.trim().is_empty() || Path::new(raw).file_name().is_none() {
                return Err(invalid_data(format!(
                    "invalid manifest metadata in '{}': invalid artifact path '{}'",
                    printable_field(&path.display().to_string()),
                    printable_field(raw)
                )));
            }
        }
    }
    Ok(header)
}

fn collect_declared_folded(
    dir: &Path,
    header: Option<&RunManifestHeader>,
) -> io::Result<(Vec<String>, Vec<String>)> {
    let Some(entries) = header.and_then(|h| h.artifacts.as_deref()) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let beam_join_ok = beam_lane_join_ok(dir, true);
    let mut missing = Vec::new();
    let mut unrecognized = Vec::new();
    for raw in entries {
        let rel = Path::new(raw);
        let Some(file_name) = rel.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_folded = Path::new(file_name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("folded"));
        if !is_folded {
            continue;
        }
        let is_nested_beam = rel
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "beam")
            && file_name.starts_with("stacks.beam.");
        let candidate = if is_nested_beam && beam_join_ok && !dir.join("beam").is_symlink() {
            dir.join("beam").join(file_name)
        } else {
            dir.join(file_name)
        };
        match inspect_source_path(&candidate)? {
            PathKind::Missing => missing.push(file_name.to_owned()),
            PathKind::File => {
                if !FOLDED_LANE_FILES
                    .iter()
                    .any(|&(_, known)| known == file_name)
                {
                    unrecognized.push(file_name.to_owned());
                }
            }
        }
    }
    missing.sort();
    missing.dedup();
    unrecognized.sort();
    unrecognized.dedup();
    Ok((missing, unrecognized))
}

fn missing_declared_error(dir: &Path, layout: &ArtifactLayout, missing: &[String]) -> io::Error {
    let names = missing
        .iter()
        .map(|name| printable_field(name))
        .collect::<Vec<_>>()
        .join(", ");
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "source stacks ({names}) declared in run.json are missing from '{}'; pass '{}' explicitly to use legacy SVG fallback",
            printable_field(&dir.display().to_string()),
            printable_field(&layout.flamegraph_svg().display().to_string())
        ),
    )
}

fn unrecognized_declared_error(
    dir: &Path,
    layout: &ArtifactLayout,
    unrecognized: &[String],
) -> io::Error {
    let names = unrecognized
        .iter()
        .map(|name| printable_field(name))
        .collect::<Vec<_>>()
        .join(", ");
    invalid_data(format!(
        "source stacks ({names}) declared in run.json in '{}' use an unrecognized lane filename; pass the .folded file directly or '{}' explicitly for legacy SVG fallback",
        printable_field(&dir.display().to_string()),
        printable_field(&layout.flamegraph_svg().display().to_string())
    ))
}

fn unknown_lane_error(
    dir: &Path,
    available: &[(&'static str, &'static str, PathBuf)],
    requested: &str,
) -> io::Error {
    let ids = available
        .iter()
        .map(|&(id, _, _)| id)
        .collect::<Vec<_>>()
        .join(", ");
    invalid_data(format!(
        "unknown lane '{}' in '{}' (available lanes: {ids})",
        printable_field(requested),
        printable_field(&dir.display().to_string())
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
            .ok_or_else(|| unknown_lane_error(dir, available, requested)),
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
    if matches!(inspect_source_path(path)?, PathKind::Missing) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("input '{}' does not exist", path.display()),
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
    } else if let Some(requested) = lane {
        if rayon_views::is_empty_worker_lane(requested) {
            return Err(invalid_data(
                "worker lane requires a non-empty worker ID after 'rayon_worker:'",
            ));
        }
        if rayon_views::is_cpu_view_lane(requested) {
            let mut source = AnalysisSource::standalone_folded(path);
            source.lane = Some(requested.to_owned());
            source.scope = Some(requested.to_owned());
            Ok(ResolvedAnalysisInput::FoldedStacks {
                path: path.to_path_buf(),
                source,
                capabilities: AnalysisCapabilities::standalone_folded(),
                warnings: Vec::new(),
            })
        } else {
            Err(invalid_data(
                "--lane applies to multi-lane run directories or multi-lane SVGs, not standalone folded stack files",
            ))
        }
    } else {
        Ok(ResolvedAnalysisInput::FoldedStacks {
            path: path.to_path_buf(),
            source: AnalysisSource::standalone_folded(path),
            capabilities: AnalysisCapabilities::standalone_folded(),
            warnings: Vec::new(),
        })
    }
}

fn looks_like_svg(path: &Path) -> io::Result<bool> {
    use io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = [0_u8; 512];
    let read = file.read(&mut buffer)?;
    let prefix = String::from_utf8_lossy(&buffer[..read]);
    let trimmed = prefix.trim_start_matches('\u{feff}').trim_start();
    let has_tag_boundary = |rest: &str, allow_close: bool| {
        rest.starts_with([' ', '\t', '\r', '\n', '>']) || (allow_close && rest.starts_with('/'))
    };
    Ok(trimmed
        .strip_prefix("<svg")
        .is_some_and(|rest| has_tag_boundary(rest, true))
        || trimmed
            .strip_prefix("<?xml")
            .is_some_and(|rest| rest.starts_with([' ', '\t', '\r', '\n', '?']))
        || trimmed
            .strip_prefix("<!DOCTYPE svg")
            .is_some_and(|rest| has_tag_boundary(rest, false)))
}

fn build_dir_metadata(
    dir: &Path,
    path: &Path,
    reported_lane: Option<&str>,
    lane_id: &str,
    run_json: Option<&serde_json::Value>,
    summary_json: Option<&serde_json::Value>,
) -> io::Result<(AnalysisSource, AnalysisCapabilities, Vec<String>)> {
    reject_beam_sidecar_replay(dir, lane_id)?;
    if let Some(rayon_meta) = try_build_rayon_dir_metadata(path, reported_lane, lane_id, run_json) {
        return Ok(rayon_meta);
    }
    let mut capabilities = AnalysisCapabilities::standalone_folded();
    let mut warnings = Vec::new();
    if lane_id.starts_with("beam_") {
        return build_beam_lane_metadata(dir, path, reported_lane, lane_id, capabilities, warnings);
    }

    let is_dual = run_json
        .and_then(|v| v.get("record_target"))
        .and_then(serde_json::Value::as_str)
        == Some("command_dual");

    if matches!(
        lane_id,
        "tasks_busy" | "tasks_scheduled" | "stitched_os_threads"
    ) {
        return build_async_lane_metadata(
            dir,
            path,
            reported_lane,
            lane_id,
            is_dual,
            run_json,
            summary_json,
            capabilities,
            warnings,
        );
    }

    let os_run_owned;
    let os_summary_owned;
    // Never fall back to root Tokio run.json/summary.json for dual os_threads stacks.
    let (eff_run, eff_summary) =
        if is_dual && matches!(lane_id, "os_threads" | rayon_views::LANE_RAYON_WORKERS) {
            let os_dir = dir.join("os_threads");
            os_run_owned = read_optional_json(&os_dir.join(artifacts::RUN_JSON))?;
            os_summary_owned = read_optional_json(&os_dir.join(artifacts::SUMMARY_JSON))?;
            (os_run_owned.as_ref(), os_summary_owned.as_ref())
        } else {
            (run_json, summary_json)
        };

    if let Some(has_symbols) = read_requested_symbols(eff_run) {
        capabilities.has_symbols = Some(has_symbols);
    }

    if let Some(profile) = eff_summary.and_then(|v| v.get("profile"))
        && has_valid_u64_field(profile, "lost_records")
        && has_valid_u64_field(profile, "lost_samples")
        && has_valid_u64_field(profile, "dropped_samples")
    {
        capabilities.has_loss_metadata = true;
    }

    let profile_kind = eff_run
        .and_then(|v| v.get("profile_kind"))
        .and_then(serde_json::Value::as_str);
    let backend = eff_run
        .and_then(|v| v.get("actual_backend"))
        .and_then(serde_json::Value::as_str);
    if backend == Some("offcpu")
        || profile_kind == Some("offcpu")
        || (backend == Some("macos_xctrace") && profile_kind == Some("async"))
    {
        capabilities.has_sched_waits = true;
    }

    let (quantity, unit, count_basis, event_kind) =
        extract_backend_metadata(eff_run, eff_summary, &mut warnings);
    push_collector_clarity_warning(eff_summary, &mut warnings);
    let scope = resolve_dir_scope(
        eff_summary,
        is_dual,
        lane_id,
        profile_kind,
        backend,
        reported_lane,
    );
    Ok((
        AnalysisSource {
            kind: AnalysisSourceKind::FoldedStacks,
            path: path.display().to_string(),
            lane: reported_lane.map(str::to_owned),
            scope,
            quantity: quantity.to_owned(),
            unit: unit.to_owned(),
            count_basis: count_basis.to_owned(),
            event_kind: event_kind.to_owned(),
        },
        capabilities,
        warnings,
    ))
}

fn reject_beam_sidecar_replay(dir: &Path, lane_id: &str) -> io::Result<()> {
    let kind = if matches!(
        lane_id,
        "tasks_busy" | "tasks_scheduled" | "stitched_os_threads"
    ) {
        "Tokio"
    } else if matches!(
        lane_id,
        rayon_views::LANE_RAYON_WORKERS
            | rayon_views::LANE_RAYON_QUEUE
            | rayon_views::LANE_RAYON_CRITICAL
    ) {
        "Rayon"
    } else {
        return Ok(());
    };
    if is_beam_sidecar_capture(dir)? {
        return Err(invalid_data(format!(
            "BEAM sidecar provenance cannot be replayed through {kind} lane '{lane_id}'"
        )));
    }
    Ok(())
}

fn try_build_rayon_dir_metadata(
    path: &Path,
    reported_lane: Option<&str>,
    lane_id: &str,
    run_json: Option<&serde_json::Value>,
) -> Option<(AnalysisSource, AnalysisCapabilities, Vec<String>)> {
    let (quantity, event_kind, has_sched_waits) = match lane_id {
        rayon_views::LANE_RAYON_QUEUE => ("rayon_queue_delay", "rayon_queue_delay", true),
        rayon_views::LANE_RAYON_CRITICAL => ("rayon_critical_path", "rayon_critical_path", false),
        _ => return None,
    };
    let mut capabilities = AnalysisCapabilities::standalone_folded();
    capabilities.has_sched_waits = has_sched_waits;
    capabilities.has_symbols = read_requested_symbols(run_json);
    Some((
        AnalysisSource {
            kind: AnalysisSourceKind::FoldedStacks,
            path: path.display().to_string(),
            lane: reported_lane.map(str::to_owned),
            scope: Some(lane_id.to_owned()),
            quantity: quantity.to_owned(),
            unit: "nanoseconds".to_owned(),
            count_basis: "duration".to_owned(),
            event_kind: event_kind.to_owned(),
        },
        capabilities,
        Vec::new(),
    ))
}

fn push_collector_clarity_warning(
    eff_summary: Option<&serde_json::Value>,
    warnings: &mut Vec<String>,
) {
    if let Some(clarity_note) = eff_summary
        .and_then(|v| v.get("collector_clarity"))
        .and_then(|v| v.get("diagnostic_note"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|note| !note.is_empty())
    {
        warnings.push(clarity_note.to_owned());
    }
}

fn validate_rayon_cpu_view_source(
    dir: &Path,
    resolved: &ResolvedAnalysisInput,
    requested: &str,
) -> io::Result<()> {
    if is_beam_sidecar_capture(dir)? {
        return Err(invalid_data(format!(
            "BEAM sidecar provenance cannot be replayed through Rayon lane '{}'",
            printable_field(requested)
        )));
    }
    if let ResolvedAnalysisInput::FoldedStacks { source, .. } = resolved
        && !rayon_views::is_cpu_source_allowed(source)
    {
        return Err(invalid_data(format!(
            "Rayon CPU view lane '{}' is unavailable for non-CPU source (quantity={}, scope={})",
            printable_field(requested),
            printable_field(&source.quantity),
            printable_field(source.scope.as_deref().unwrap_or(UNKNOWN_VALUE))
        )));
    }
    Ok(())
}

fn resolve_dir_scope(
    eff_summary: Option<&serde_json::Value>,
    is_dual: bool,
    lane_id: &str,
    profile_kind: Option<&str>,
    backend: Option<&str>,
    reported_lane: Option<&str>,
) -> Option<String> {
    if lane_id == rayon_views::LANE_RAYON_WORKERS {
        return Some(rayon_views::LANE_RAYON_WORKERS.to_owned());
    }
    eff_summary
        .and_then(|v| v.get("scope"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            if (is_dual || profile_kind == Some("async")) && lane_id == "os_threads" {
                Some("os_threads".to_owned())
            } else if backend == Some("offcpu") || profile_kind == Some("offcpu") {
                Some("workload_process_and_threads".to_owned())
            } else if backend == Some("linux_perf")
                || (backend == Some("macos_xctrace") && profile_kind == Some("cpu"))
            {
                Some("cpu".to_owned())
            } else {
                reported_lane.map(str::to_owned)
            }
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JoinStatusState {
    Verified(u32),
    Missing,
    Invalid,
}

fn beam_lane_join_ok(dir: &Path, has_run_json: bool) -> bool {
    match read_join_status_file(&dir.join("beam/join-status.txt")) {
        JoinStatusState::Verified(_) => true,
        JoinStatusState::Missing => !has_run_json,
        JoinStatusState::Invalid => false,
    }
}

pub(crate) fn is_beam_sidecar_capture(dir: &Path) -> io::Result<bool> {
    Ok(read_capture_record(dir)?.is_some_and(|(_, record)| record.record_target == "beam_sidecar"))
}

fn read_join_status_file(path: &Path) -> JoinStatusState {
    use std::io::Read as _;

    const PREFIX: &[u8] = b"BEAM sidecar joined to native PID ";

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return JoinStatusState::Invalid,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return JoinStatusState::Missing,
        Err(_) => return JoinStatusState::Invalid,
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return JoinStatusState::Missing,
        Err(_) => return JoinStatusState::Invalid,
    };
    let Ok(meta) = file.metadata() else {
        return JoinStatusState::Invalid;
    };
    if !meta.file_type().is_file() {
        return JoinStatusState::Invalid;
    }
    let mut limited = file.take(257);
    let mut buf = [0_u8; 257];
    let mut read = 0_usize;
    while read < buf.len() {
        match limited.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return JoinStatusState::Invalid,
        }
    }
    let Some(rest) = buf[..read].strip_prefix(PREFIX) else {
        return JoinStatusState::Invalid;
    };
    let digit_len = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digit_len == 0 || rest[0] == b'0' {
        return JoinStatusState::Invalid;
    }
    let tail = &rest[digit_len..];
    let has_delimiter = tail
        .first()
        .is_some_and(|byte| matches!(byte, b'.' | b'\n' | b'\r'));
    let confirmed_eof = tail.is_empty() && read < buf.len();
    if !has_delimiter && !confirmed_eof {
        return JoinStatusState::Invalid;
    }
    let Ok(digits) = std::str::from_utf8(&rest[..digit_len]) else {
        return JoinStatusState::Invalid;
    };
    match digits.parse::<u32>() {
        Ok(pid) if pid > 0 => JoinStatusState::Verified(pid),
        _ => JoinStatusState::Invalid,
    }
}

fn build_beam_lane_metadata(
    dir: &Path,
    path: &Path,
    reported_lane: Option<&str>,
    lane_id: &str,
    mut capabilities: AnalysisCapabilities,
    mut warnings: Vec<String>,
) -> io::Result<(AnalysisSource, AnalysisCapabilities, Vec<String>)> {
    let (capture_path, capture) =
        read_capture_record(path.parent().unwrap_or(dir))?.ok_or_else(|| {
            invalid_data(format!(
                "BEAM folded lane '{lane_id}' requires typed provenance in capture.json"
            ))
        })?;
    let expected = match lane_id {
        "beam_samples" => ("sample_count", "samples"),
        "beam_reductions" => ("reductions", "reductions"),
        _ => {
            return Err(invalid_data(format!(
                "unsupported BEAM lane '{lane_id}'; select beam_samples or beam_reductions"
            )));
        }
    };
    let series = capture
        .series
        .iter()
        .find(|series| series.id == lane_id)
        .ok_or_else(|| invalid_data(format!(
            "BEAM capture '{}' has no typed series '{lane_id}'; folded content cannot be interpreted safely",
            capture_path.display()
        )))?;
    let quantity = series.quantity.as_str();
    let unit = series.unit.as_str();
    if (quantity, unit) != expected {
        return Err(invalid_data(format!(
            "BEAM lane '{}' provenance mismatch: expected quantity={} unit={}, found quantity={} unit={}",
            lane_id, expected.0, expected.1, quantity, unit
        )));
    }
    if series.coverage.status == crate::capture::CoverageStatus::Unavailable {
        return Err(invalid_data(format!(
            "BEAM lane '{lane_id}' is marked unavailable in capture provenance"
        )));
    }
    let meta = series.beam.as_ref().ok_or_else(|| {
        invalid_data(format!(
            "BEAM lane '{lane_id}' is missing typed BEAM identity in capture provenance"
        ))
    })?;
    if meta.schema_version != crate::beam::capture::BEAM_SIDECAR_SCHEMA_VERSION
        || meta.node.exec_incarnation.trim().is_empty()
        || meta.metric_kind != crate::beam::capture::BeamMetricKind::Counter
    {
        return Err(invalid_data(format!(
            "BEAM lane '{lane_id}' is missing typed BEAM identity in capture provenance"
        )));
    }
    if meta.relabeled_jit {
        return Err(invalid_data(format!(
            "BEAM lane '{lane_id}' rejects relabeled JIT provenance"
        )));
    }
    verify_joined_beam_pid(dir, path, lane_id, series, meta)?;
    capabilities.has_loss_metadata = series.coverage.dropped_records.is_some();
    if series.coverage.status != crate::capture::CoverageStatus::Complete {
        warnings.push(format!(
            "BEAM lane '{lane_id}' coverage status is {:?}",
            series.coverage.status
        ));
    }
    if let Some(dropped) = series.coverage.dropped_records
        && dropped > 0
    {
        warnings.push(format!("BEAM lane '{lane_id}' dropped {dropped} record(s)"));
    }
    Ok((
        AnalysisSource {
            kind: AnalysisSourceKind::FoldedStacks,
            path: path.display().to_string(),
            lane: reported_lane.map(str::to_owned),
            scope: Some("beam".to_owned()),
            quantity: quantity.to_owned(),
            unit: unit.to_owned(),
            count_basis: "weight".to_owned(),
            event_kind: lane_id.to_owned(),
        },
        capabilities,
        warnings,
    ))
}

fn verify_joined_beam_pid(
    dir: &Path,
    path: &Path,
    lane_id: &str,
    series: &crate::capture::MeasurementSeries,
    meta: &crate::beam::capture::BeamSeriesMeta,
) -> io::Result<()> {
    let join_path = if path.parent().is_some_and(|parent| parent == dir) {
        dir.join("join-status.txt")
    } else {
        dir.join("beam/join-status.txt")
    };
    match read_join_status_file(&join_path) {
        JoinStatusState::Missing => return Ok(()),
        JoinStatusState::Invalid => {
            return Err(invalid_data(format!(
                "BEAM lane '{lane_id}' has invalid join-status.txt"
            )));
        }
        JoinStatusState::Verified(joined_pid) => {
            if series.process.pid != Some(joined_pid) || meta.node.os_pid != Some(joined_pid) {
                return Err(invalid_data(format!(
                    "BEAM lane '{lane_id}' joined PID {joined_pid} does not match capture identity"
                )));
            }
            if join_path.parent().is_some_and(|p| p != dir)
                && let Some((_, parent_capture)) = read_capture_record(dir)?
            {
                let parent_pids: BTreeSet<u32> = parent_capture
                    .series
                    .iter()
                    .filter_map(|s| s.process.pid)
                    .collect();
                if parent_pids.len() == 1 && !parent_pids.contains(&joined_pid) {
                    return Err(invalid_data(format!(
                        "BEAM lane '{lane_id}' joined PID {joined_pid} does not match parent capture PID"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_beam_diff(before: &AnalysisSource, after: &AnalysisSource) -> io::Result<()> {
    let load = |source: &AnalysisSource| {
        let dir = Path::new(&source.path)
            .parent()
            .ok_or_else(|| invalid_data("missing BEAM run"))?;
        let (_, record) =
            read_capture_record(dir)?.ok_or_else(|| invalid_data("missing BEAM capture"))?;
        let series = record
            .series
            .into_iter()
            .find(|s| s.id == source.event_kind)
            .ok_or_else(|| invalid_data("missing BEAM series"))?;
        let meta = series
            .beam
            .ok_or_else(|| invalid_data("missing BEAM identity"))?;
        let (Some(start_ns), Some(end_ns)) = (series.window.start_ns, series.window.end_ns) else {
            return Err(invalid_data(
                "cannot diff BEAM runs with incomplete clock or loss coverage",
            ));
        };
        if series.coverage.status != crate::capture::CoverageStatus::Complete
            || series.coverage.dropped_records != Some(0)
            || !series.clock.is_comparable_monotonic()
            || start_ns >= end_ns
        {
            return Err(invalid_data(
                "cannot diff BEAM runs with incomplete clock or loss coverage",
            ));
        }
        if meta.relabeled_jit {
            return Err(invalid_data(
                "cannot diff BEAM runs with relabeled JIT samples",
            ));
        }
        if meta.node.exec_incarnation.trim().is_empty() {
            return Err(invalid_data(
                "cannot diff BEAM runs without exec incarnation identity",
            ));
        }
        let otp_release = meta
            .node
            .otp_release
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| invalid_data("cannot diff BEAM runs with missing OTP release"))?;
        let erts_version = meta
            .node
            .erts_version
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| invalid_data("cannot diff BEAM runs with missing ERTS version"))?;
        if let Some(ref epoch) = meta.code_epoch
            && epoch
                .md5_hex
                .as_deref()
                .is_none_or(|digest| digest.trim().is_empty())
        {
            return Err(invalid_data(
                "cannot diff BEAM runs with incomplete code epoch digest",
            ));
        }
        Ok((
            series.source,
            series.method,
            series.clock,
            meta.runtime_source,
            meta.relabeled_jit,
            meta.code_epoch,
            meta.stratum,
            meta.scheduler_class,
            meta.shared_owner_group,
            meta.node.jit_mode,
            otp_release,
            erts_version,
        ))
    };
    if before.scope != after.scope
        || before.lane != after.lane
        || before.event_kind != after.event_kind
        || load(before)? != load(after)?
    {
        return Err(invalid_data(
            "cannot diff BEAM runs with different scope, cohort, event, method, clock or runtime",
        ));
    }
    Ok(())
}

fn read_capture_record(dir: &Path) -> io::Result<Option<(PathBuf, crate::capture::CaptureRecord)>> {
    let path = dir.join(artifacts::CAPTURE_JSON);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let record = crate::capture::CaptureRecord::from_json_str(&text).map_err(|error| {
        invalid_data(format!(
            "invalid capture.json '{}': {error}",
            path.display()
        ))
    })?;
    Ok(Some((path, record)))
}

#[allow(clippy::too_many_arguments)]
fn build_async_lane_metadata(
    dir: &Path,
    path: &Path,
    reported_lane: Option<&str>,
    lane_id: &str,
    is_dual: bool,
    run_json: Option<&serde_json::Value>,
    summary_json: Option<&serde_json::Value>,
    mut capabilities: AnalysisCapabilities,
    warnings: Vec<String>,
) -> io::Result<(AnalysisSource, AnalysisCapabilities, Vec<String>)> {
    let os_run_owned;
    let symbol_manifest = if is_dual && lane_id == "stitched_os_threads" {
        let os_dir = dir.join("os_threads");
        os_run_owned = read_optional_json(&os_dir.join(artifacts::RUN_JSON))?;
        os_run_owned.as_ref()
    } else {
        run_json
    };
    if let Some(has_symbols) = read_requested_symbols(symbol_manifest) {
        capabilities.has_symbols = Some(has_symbols);
    }
    capabilities.has_async_tasks = true;
    capabilities.has_sched_waits = matches!(lane_id, "tasks_scheduled" | "stitched_os_threads");
    // Console dropped_events covers only the two console-derived task lanes,
    // never scheduler/stitch inputs for stitched_os_threads.
    capabilities.has_loss_metadata = matches!(lane_id, "tasks_busy" | "tasks_scheduled")
        && summary_json.is_some_and(|summary| has_valid_u64_field(summary, "dropped_events"));
    let (quantity, event_kind) = match lane_id {
        "tasks_busy" => ("task_busy_time", "task_busy"),
        "tasks_scheduled" => ("task_scheduled_wait", "task_scheduled"),
        _ => ("stitched_blocked_time", "stitched_os_threads"),
    };
    Ok((
        AnalysisSource {
            kind: AnalysisSourceKind::FoldedStacks,
            path: path.display().to_string(),
            lane: reported_lane.map(str::to_owned),
            scope: Some(lane_id.to_owned()),
            quantity: quantity.to_owned(),
            unit: "nanoseconds".to_owned(),
            count_basis: "duration".to_owned(),
            event_kind: event_kind.to_owned(),
        },
        capabilities,
        warnings,
    ))
}

fn read_requested_symbols(run_json: Option<&serde_json::Value>) -> Option<bool> {
    run_json
        .and_then(|v| v.get("requested_controls"))
        .and_then(|v| v.get("symbols"))
        .and_then(serde_json::Value::as_bool)
}

fn has_valid_u64_field(obj: &serde_json::Value, key: &str) -> bool {
    obj.get(key).and_then(serde_json::Value::as_u64).is_some()
}

fn extract_backend_metadata<'a>(
    eff_run: Option<&'a serde_json::Value>,
    eff_summary: Option<&'a serde_json::Value>,
    warnings: &mut Vec<String>,
) -> (&'a str, &'a str, &'a str, &'a str) {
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
            let (quantity, unit) = match event {
                "cycles" => ("cpu_cycles", "cycles"),
                "cpu-clock" | "task-clock" => ("cpu_time", "nanoseconds"),
                _ => (UNKNOWN_VALUE, summary_unit.unwrap_or(UNKNOWN_VALUE)),
            };
            (quantity, unit, "period_weight", event)
        }
        Some("macos_xctrace") => {
            let unit = if let Some(unit) = summary_unit {
                unit
            } else if profile_kind == Some("cpu") {
                warnings.push(
                    "xctrace summary.json is missing; cannot verify whether folded weights stayed in the native unit or fell back to sample counts"
                        .to_owned(),
                );
                UNKNOWN_VALUE
            } else {
                measurement
                    .and_then(|m| m.get("weight_unit"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(UNKNOWN_VALUE)
            };
            let quantity = match profile_kind {
                Some("offcpu" | "async") => "off_cpu_wait",
                Some("cpu") => match unit {
                    "nanoseconds" => "cpu_time",
                    "cycles" => "cpu_cycles",
                    "samples" => "sample_count",
                    _ => UNKNOWN_VALUE,
                },
                _ => UNKNOWN_VALUE,
            };
            let basis = if unit == "samples" {
                "samples"
            } else {
                "weight"
            };
            (quantity, unit, basis, profile_kind.unwrap_or(UNKNOWN_VALUE))
        }
        Some("offcpu") => (
            "off_cpu_wait",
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
            let quantity = match profile_kind {
                Some("cpu") => match unit {
                    "nanoseconds" => "cpu_time",
                    "cycles" => "cpu_cycles",
                    "samples" => "sample_count",
                    _ => UNKNOWN_VALUE,
                },
                Some("offcpu") => "off_cpu_wait",
                _ => UNKNOWN_VALUE,
            };
            (
                quantity,
                unit,
                "weight",
                profile_kind.unwrap_or(UNKNOWN_VALUE),
            )
        }
    }
}

fn extract_summary_unit(summary: &serde_json::Value) -> Option<&str> {
    summary
        .get("profile")
        .and_then(|v| v.get("weight_unit"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            summary
                .get("weight_unit")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            summary
                .get("blocked_stacks")
                .and_then(|v| v.get("unit"))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
}

fn should_analyze_rayon(source: &AnalysisSource) -> bool {
    if source.kind != AnalysisSourceKind::FoldedStacks || source.quantity == "off_cpu_wait" {
        return false;
    }
    if source
        .lane
        .as_deref()
        .is_some_and(rayon_views::is_rayon_view_lane)
    {
        return false;
    }
    if !matches!(source.lane.as_deref(), None | Some("os_threads")) {
        return false;
    }
    !matches!(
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

fn load_summary_rayon_worker_balance(
    input: &Path,
    source: &AnalysisSource,
) -> Option<crate::summary::rayon::RayonWorkerBalance> {
    if !input.is_dir() {
        return None;
    }
    let os_summary = input.join("os_threads").join(artifacts::SUMMARY_JSON);
    let summary_path = if source.lane.as_deref() == Some("os_threads") && os_summary.is_file() {
        os_summary
    } else {
        input.join(artifacts::SUMMARY_JSON)
    };
    let summary = read_optional_json(&summary_path).ok()??;
    let rayon = summary.get("rayon")?;
    if rayon
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        != Some(u64::from(
            crate::summary::rayon::RAYON_SUMMARY_SCHEMA_VERSION,
        ))
    {
        return None;
    }
    let balance = rayon.get("worker_balance")?;
    serde_json::from_value(balance.clone()).ok()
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

pub(crate) fn parse_folded_line_exact(line: &str, line_number: usize) -> io::Result<(&str, u64)> {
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
    if stack.split(';').any(str::is_empty) {
        return Err(invalid_data(format!(
            "line {line_number}: empty frame in stack"
        )));
    }
    if raw_weight.is_empty() || !raw_weight.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_data(format!(
            "line {line_number}: invalid integer weight '{}'",
            printable_field(raw_weight)
        )));
    }
    let weight = raw_weight.parse::<u64>().map_err(|error| {
        invalid_data(format!(
            "line {line_number}: invalid weight '{}': {error}",
            printable_field(raw_weight)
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
