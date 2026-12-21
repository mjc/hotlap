//! Mixed host-native and embedded WebAssembly stack classification.
//!
//! Folded stacks from embedded WASM engines interleave host symbols, engine
//! runtime frames, hostcall trampolines and guest frames. The analyzer keeps
//! those domains separate, disambiguates identical guest function indices from
//! different modules, and attributes boundary crossings.
//!
//! Exclusive weight is charged to the leaf frame. Inclusive weight is charged
//! once per category (or guest module) per folded stack, so inclusive totals
//! never exceed the input weight.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// Guest frames with no module evidence share this bucket.
pub const UNATTRIBUTED_MODULE: &str = "<unattributed>";

/// One classified frame from a mixed host/WASM stack.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WasmFrameDomain {
    /// Native host code outside the WASM engine.
    HostNative,
    /// Engine, compiler, JIT or VM bookkeeping.
    WasmRuntime,
    /// Boundary code that enters or leaves a guest, such as a hostcall stub.
    HostcallTrampoline,
    /// Guest code, optionally attributed to a module or component.
    GuestWasm { module_id: Option<String> },
    /// A frame with no reliable classification.
    Unknown,
}

impl WasmFrameDomain {
    /// Classifies a folded-stack frame from its symbol text.
    #[must_use]
    pub fn classify(frame: &str) -> Self {
        let trimmed = frame.trim();
        if trimmed.is_empty() {
            return Self::Unknown;
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_unknown_marker(&lower) {
            return Self::Unknown;
        }

        // V8 module URLs and wasm-function frames are guest code even when the
        // URL also names the V8 runtime.
        if v8_module_id(trimmed).is_some() {
            return Self::GuestWasm {
                module_id: v8_module_id(trimmed),
            };
        }
        if lower.contains("wasm-function[")
            || lower.contains("wasm_function[")
            || lower == "wasm-function"
        {
            return Self::GuestWasm {
                module_id: module_prefix(trimmed),
            };
        }

        // Boundary stubs win over engine namespaces so hostcall frames are not
        // folded into generic runtime overhead.
        if is_hostcall_trampoline(&lower) {
            return Self::HostcallTrampoline;
        }
        if is_wasm_runtime(&lower) {
            return Self::WasmRuntime;
        }

        // `func[N]` / `function[N]` conventions, including module-qualified
        // forms such as `module-a!func[0]` and `wasm[0]::function[3]`.
        if has_guest_marker(trimmed) {
            return Self::GuestWasm {
                module_id: module_prefix(trimmed),
            };
        }

        if lower.starts_with("wasm://")
            || matches!(lower.as_str(), "wasm" | "<wasm>" | "wasm guest" | "guest")
        {
            return Self::GuestWasm {
                module_id: module_prefix(trimmed),
            };
        }

        if is_host_native(&lower, trimmed) {
            return Self::HostNative;
        }

        Self::Unknown
    }

    /// Collapses the frame to an aggregate category.
    #[must_use]
    pub fn category(&self) -> WasmDomainCategory {
        match self {
            Self::HostNative => WasmDomainCategory::HostNative,
            Self::WasmRuntime => WasmDomainCategory::WasmRuntime,
            Self::HostcallTrampoline => WasmDomainCategory::HostcallTrampoline,
            Self::GuestWasm { .. } => WasmDomainCategory::GuestWasm,
            Self::Unknown => WasmDomainCategory::Unknown,
        }
    }

    /// Returns the module evidence carried by a guest frame.
    #[must_use]
    pub fn module_id(&self) -> Option<&str> {
        match self {
            Self::GuestWasm { module_id } => module_id.as_deref(),
            _ => None,
        }
    }

    /// Reports whether the frame is guest code.
    #[must_use]
    pub fn is_guest(&self) -> bool {
        matches!(self, Self::GuestWasm { .. })
    }
}

/// Aggregate frame categories used for weight accounting.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmDomainCategory {
    HostNative,
    WasmRuntime,
    HostcallTrampoline,
    GuestWasm,
    Unknown,
}

/// Weight per aggregate frame category.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WasmDomainWeights {
    pub host_native: u64,
    pub wasm_runtime: u64,
    pub hostcall_trampoline: u64,
    pub guest_wasm: u64,
    pub unknown: u64,
}

impl WasmDomainWeights {
    /// Adds weight to one category.
    pub fn add(&mut self, category: WasmDomainCategory, weight: u64) {
        let slot = match category {
            WasmDomainCategory::HostNative => &mut self.host_native,
            WasmDomainCategory::WasmRuntime => &mut self.wasm_runtime,
            WasmDomainCategory::HostcallTrampoline => &mut self.hostcall_trampoline,
            WasmDomainCategory::GuestWasm => &mut self.guest_wasm,
            WasmDomainCategory::Unknown => &mut self.unknown,
        };
        *slot = slot.saturating_add(weight);
    }

    /// Returns the weight recorded for one category.
    #[must_use]
    pub fn get(&self, category: WasmDomainCategory) -> u64 {
        match category {
            WasmDomainCategory::HostNative => self.host_native,
            WasmDomainCategory::WasmRuntime => self.wasm_runtime,
            WasmDomainCategory::HostcallTrampoline => self.hostcall_trampoline,
            WasmDomainCategory::GuestWasm => self.guest_wasm,
            WasmDomainCategory::Unknown => self.unknown,
        }
    }

    /// Returns the sum of all category weights.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.host_native
            .saturating_add(self.wasm_runtime)
            .saturating_add(self.hostcall_trampoline)
            .saturating_add(self.guest_wasm)
            .saturating_add(self.unknown)
    }

    fn render(&self, total: u64) -> String {
        format!(
            "host-native {} ({:.1}%), wasm-runtime {} ({:.1}%), hostcall {} ({:.1}%), guest {} ({:.1}%), unknown {} ({:.1}%)",
            self.host_native,
            percent(self.host_native, total),
            self.wasm_runtime,
            percent(self.wasm_runtime, total),
            self.hostcall_trampoline,
            percent(self.hostcall_trampoline, total),
            self.guest_wasm,
            percent(self.guest_wasm, total),
            self.unknown,
            percent(self.unknown, total),
        )
    }
}

/// Weight attributed to one guest module or component.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WasmGuestModuleWeight {
    /// Canonical module name, hash or `<unattributed>`.
    pub module_id: String,
    /// Weight of stacks that contain this module.
    pub inclusive_weight: u64,
    /// Weight of stacks whose leaf belongs to this module.
    pub exclusive_weight: u64,
    /// Raw guest frame observations in this module.
    pub guest_frames: u64,
    /// Raw folded stacks that contain this module.
    pub stacks: u64,
    /// Raw guest frames without a function index or symbol.
    pub unsymbolized_frames: u64,
    /// Canonical guest function labels, sorted and deduplicated.
    pub functions: Vec<String>,
}

/// Weighted crossings and raw stack observations for one boundary kind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WasmTransitionCounts {
    /// Weighted adjacent-frame crossings.
    pub crossings: u64,
    /// Raw folded stacks that contain at least one such crossing.
    pub stacks: u64,
}

/// Named host/guest boundary kinds.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmBoundaryKind {
    HostToGuest,
    GuestToHostcall,
    HostcallToGuest,
    HostcallToHost,
    GuestToHost,
    Runtime,
    Other,
}

impl WasmBoundaryKind {
    fn between(from: WasmDomainCategory, to: WasmDomainCategory) -> Self {
        use WasmDomainCategory as Category;
        match (from, to) {
            (Category::HostNative, Category::GuestWasm) => Self::HostToGuest,
            (Category::GuestWasm, Category::HostcallTrampoline) => Self::GuestToHostcall,
            (Category::HostcallTrampoline, Category::GuestWasm) => Self::HostcallToGuest,
            (Category::HostcallTrampoline, Category::HostNative) => Self::HostcallToHost,
            (Category::GuestWasm, Category::HostNative) => Self::GuestToHost,
            _ if from == Category::WasmRuntime || to == Category::WasmRuntime => Self::Runtime,
            _ => Self::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::HostToGuest => "host->guest",
            Self::GuestToHostcall => "guest->hostcall",
            Self::HostcallToGuest => "hostcall->guest",
            Self::HostcallToHost => "hostcall->host",
            Self::GuestToHost => "guest->host",
            Self::Runtime => "runtime",
            Self::Other => "other",
        }
    }
}

/// Boundary crossing summary for a mixed stack corpus.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WasmTransitionSummary {
    pub host_to_guest: WasmTransitionCounts,
    pub guest_to_hostcall: WasmTransitionCounts,
    pub hostcall_to_guest: WasmTransitionCounts,
    pub hostcall_to_host: WasmTransitionCounts,
    pub guest_to_host: WasmTransitionCounts,
    pub runtime_boundaries: WasmTransitionCounts,
    pub other_boundaries: WasmTransitionCounts,
    /// Weighted crossings over all adjacent pairs, counted once per pair.
    pub total_crossings: u64,
    /// Raw folded stacks with at least one crossing.
    pub stacks_with_crossings: u64,
    /// Weighted crossings with a guest endpoint. Overlaps host observations.
    pub guest_side_observations: u64,
    /// Weighted crossings with a host/runtime/trampoline endpoint. Overlaps guest observations.
    pub host_side_observations: u64,
}

impl WasmTransitionSummary {
    /// Returns the counts for one boundary kind.
    #[must_use]
    pub fn get(&self, kind: WasmBoundaryKind) -> &WasmTransitionCounts {
        match kind {
            WasmBoundaryKind::HostToGuest => &self.host_to_guest,
            WasmBoundaryKind::GuestToHostcall => &self.guest_to_hostcall,
            WasmBoundaryKind::HostcallToGuest => &self.hostcall_to_guest,
            WasmBoundaryKind::HostcallToHost => &self.hostcall_to_host,
            WasmBoundaryKind::GuestToHost => &self.guest_to_host,
            WasmBoundaryKind::Runtime => &self.runtime_boundaries,
            WasmBoundaryKind::Other => &self.other_boundaries,
        }
    }

    fn get_mut(&mut self, kind: WasmBoundaryKind) -> &mut WasmTransitionCounts {
        match kind {
            WasmBoundaryKind::HostToGuest => &mut self.host_to_guest,
            WasmBoundaryKind::GuestToHostcall => &mut self.guest_to_hostcall,
            WasmBoundaryKind::HostcallToGuest => &mut self.hostcall_to_guest,
            WasmBoundaryKind::HostcallToHost => &mut self.hostcall_to_host,
            WasmBoundaryKind::GuestToHost => &mut self.guest_to_host,
            WasmBoundaryKind::Runtime => &mut self.runtime_boundaries,
            WasmBoundaryKind::Other => &mut self.other_boundaries,
        }
    }

    fn record(
        &mut self,
        from: WasmDomainCategory,
        to: WasmDomainCategory,
        weight: u64,
    ) -> Option<WasmBoundaryKind> {
        if from == to {
            return None;
        }
        let kind = WasmBoundaryKind::between(from, to);
        let counts = self.get_mut(kind);
        counts.crossings = counts.crossings.saturating_add(weight);
        self.total_crossings = self.total_crossings.saturating_add(weight);
        if from == WasmDomainCategory::GuestWasm || to == WasmDomainCategory::GuestWasm {
            self.guest_side_observations = self.guest_side_observations.saturating_add(weight);
        }
        if is_host_side(from) || is_host_side(to) {
            self.host_side_observations = self.host_side_observations.saturating_add(weight);
        }
        Some(kind)
    }
}

fn is_host_side(category: WasmDomainCategory) -> bool {
    matches!(
        category,
        WasmDomainCategory::HostNative
            | WasmDomainCategory::WasmRuntime
            | WasmDomainCategory::HostcallTrampoline
    )
}

/// Evidence about guest profiling hook availability.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WasmMixedCoverage {
    /// True when at least one guest frame was observed.
    pub guest_hooks_detected: bool,
    /// Raw guest frame observations.
    pub guest_frames: u64,
    /// Inclusive guest weight.
    pub guest_weight: u64,
    /// Inclusive host-native weight, preserved even without guest hooks.
    pub host_native_weight: u64,
    /// Inclusive engine/VM weight.
    pub runtime_weight: u64,
    /// Inclusive hostcall/trampoline weight.
    pub hostcall_weight: u64,
    /// Inclusive unknown weight.
    pub unknown_weight: u64,
    /// Inclusive weight of stacks with an unsymbolized guest frame.
    pub unsymbolized_guest_weight: u64,
    /// Canonical module identifiers, excluding `<unattributed>`.
    pub modules_detected: Vec<String>,
    /// Human-readable caveats.
    pub notes: Vec<String>,
}

/// Complete analysis of a mixed host/WASM folded stack corpus.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WasmMixedSummary {
    /// Sum of parsed folded counts.
    pub total_weight: u64,
    /// Number of parsed folded stacks.
    pub stacks: u64,
    /// Number of successfully parsed lines.
    pub parsed_lines: u64,
    /// Number of non-empty lines that were not valid folded stacks.
    pub malformed_lines: u64,
    /// Weight charged to leaf frames.
    pub exclusive: WasmDomainWeights,
    /// Weight charged once per category per stack.
    pub inclusive: WasmDomainWeights,
    /// Guest module weights, highest inclusive weight first.
    pub guest_modules: Vec<WasmGuestModuleWeight>,
    /// Host/guest boundary crossings.
    pub transitions: WasmTransitionSummary,
    /// Guest hook availability and evidence.
    pub coverage: WasmMixedCoverage,
}

impl WasmMixedSummary {
    /// Renders a stable human-readable report.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.render_totals(&mut out);
        self.render_modules(&mut out);
        self.render_transitions(&mut out);
        self.render_coverage(&mut out);
        out
    }

    fn render_totals(&self, out: &mut String) {
        writeln!(
            out,
            "mixed host/WASM stacks: {} folded stacks, {} parsed lines, {} malformed, weight {}",
            self.stacks, self.parsed_lines, self.malformed_lines, self.total_weight
        )
        .expect("writing to a string cannot fail");
        writeln!(
            out,
            "exclusive: {}",
            self.exclusive.render(self.total_weight)
        )
        .expect("writing to a string cannot fail");
        writeln!(
            out,
            "inclusive: {}",
            self.inclusive.render(self.total_weight)
        )
        .expect("writing to a string cannot fail");
    }

    fn render_modules(&self, out: &mut String) {
        if self.guest_modules.is_empty() {
            writeln!(out, "guest modules: none").expect("writing to a string cannot fail");
            return;
        }
        writeln!(out, "guest modules:").expect("writing to a string cannot fail");
        for module in &self.guest_modules {
            writeln!(
                out,
                "  {}: inclusive {}, exclusive {}, stacks {}, frames {}, unsymbolized {}, functions {}",
                module.module_id,
                module.inclusive_weight,
                module.exclusive_weight,
                module.stacks,
                module.guest_frames,
                module.unsymbolized_frames,
                module.functions.len()
            )
            .expect("writing to a string cannot fail");
        }
    }

    fn render_transitions(&self, out: &mut String) {
        writeln!(
            out,
            "transitions: {} crossings across {} stacks",
            self.transitions.total_crossings, self.transitions.stacks_with_crossings
        )
        .expect("writing to a string cannot fail");
        for kind in [
            WasmBoundaryKind::HostToGuest,
            WasmBoundaryKind::GuestToHostcall,
            WasmBoundaryKind::HostcallToGuest,
            WasmBoundaryKind::HostcallToHost,
            WasmBoundaryKind::GuestToHost,
            WasmBoundaryKind::Runtime,
            WasmBoundaryKind::Other,
        ] {
            let counts = self.transitions.get(kind);
            if counts.crossings > 0 {
                writeln!(
                    out,
                    "  {}: {} crossings in {} stacks",
                    kind.label(),
                    counts.crossings,
                    counts.stacks
                )
                .expect("writing to a string cannot fail");
            }
        }
        writeln!(
            out,
            "  guest-side observations {}, host-side observations {} (overlapping)",
            self.transitions.guest_side_observations, self.transitions.host_side_observations
        )
        .expect("writing to a string cannot fail");
    }

    fn render_coverage(&self, out: &mut String) {
        let coverage = &self.coverage;
        writeln!(
            out,
            "coverage: guest hooks {}",
            if coverage.guest_hooks_detected {
                "detected"
            } else {
                "not detected"
            }
        )
        .expect("writing to a string cannot fail");
        writeln!(
            out,
            "  guest {}, host-native {}, wasm-runtime {}, hostcall {}, unknown {}",
            coverage.guest_weight,
            coverage.host_native_weight,
            coverage.runtime_weight,
            coverage.hostcall_weight,
            coverage.unknown_weight
        )
        .expect("writing to a string cannot fail");
        writeln!(
            out,
            "  unsymbolized guest {}",
            coverage.unsymbolized_guest_weight
        )
        .expect("writing to a string cannot fail");
        if !coverage.modules_detected.is_empty() {
            writeln!(out, "  modules {}", coverage.modules_detected.join(", "))
                .expect("writing to a string cannot fail");
        }
        for note in &coverage.notes {
            writeln!(out, "  note: {note}").expect("writing to a string cannot fail");
        }
    }
}

/// Canonicalizes guest frames across modules and components.
#[derive(Clone, Debug, Default)]
pub struct WasmModuleDisambiguator {
    modules: BTreeSet<String>,
}

impl WasmModuleDisambiguator {
    /// Creates an empty disambiguator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns every module identifier observed so far.
    #[must_use]
    pub fn modules(&self) -> &BTreeSet<String> {
        &self.modules
    }

    /// Canonicalizes one folded stack.
    ///
    /// Guest frames that already name a module keep it. Bare guest frames take
    /// the nearest module marker in the stack, preferring the preceding marker
    /// on a tie. With no marker they stay unattributed.
    #[must_use]
    pub fn canonicalize_stack<'a>(
        &mut self,
        frames: impl IntoIterator<Item = &'a str>,
    ) -> Vec<String> {
        let frames = frames.into_iter().collect::<Vec<_>>();
        let explicit = frames
            .iter()
            .map(|frame| {
                WasmFrameDomain::classify(frame)
                    .module_id()
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>();
        let positions = explicit
            .iter()
            .enumerate()
            .filter_map(|(index, module)| module.as_ref().map(|module| (index, module.as_str())))
            .collect::<Vec<_>>();
        self.modules
            .extend(positions.iter().map(|(_, module)| (*module).to_owned()));

        frames
            .iter()
            .enumerate()
            .map(|(index, frame)| match WasmFrameDomain::classify(frame) {
                WasmFrameDomain::GuestWasm { module_id } => {
                    let module = module_id
                        .as_deref()
                        .or_else(|| nearest_module(index, &positions));
                    canonical_guest_frame(frame, module)
                }
                _ => frame.trim().to_owned(),
            })
            .collect()
    }
}

/// Returns a canonical guest label for a frame.
///
/// Module-qualified labels keep identical function indices from distinct
/// modules or components separate.
#[must_use]
pub fn canonical_guest_frame(frame: &str, module_id: Option<&str>) -> String {
    let label = guest_function_label(frame);
    match module_id {
        Some(module) if !module.is_empty() => format!("{module}!{label}"),
        _ => label,
    }
}

/// Analyzes newline-separated folded stacks.
#[must_use]
pub fn analyze_mixed_wasm_folded(input: &str) -> WasmMixedSummary {
    analyze_mixed_wasm_lines(input.lines())
}

/// Analyzes an iterator of folded stack lines.
#[must_use]
pub fn analyze_mixed_wasm_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> WasmMixedSummary {
    let mut analysis = Analysis::default();
    for line in lines {
        analysis.record_line(line);
    }
    analysis.finish()
}

#[derive(Default)]
struct Analysis {
    total_weight: u64,
    stacks: u64,
    parsed_lines: u64,
    malformed_lines: u64,
    exclusive: WasmDomainWeights,
    inclusive: WasmDomainWeights,
    modules: BTreeMap<String, ModuleAccumulator>,
    transitions: WasmTransitionSummary,
    coverage: WasmMixedCoverage,
    disambiguator: WasmModuleDisambiguator,
}

impl Analysis {
    fn record_line(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            return;
        }
        let Some((stack, weight)) = parse_folded_line(line) else {
            self.malformed_lines = self.malformed_lines.saturating_add(1);
            return;
        };
        self.record_stack(stack, weight);
    }

    fn record_stack(&mut self, stack: &str, weight: u64) {
        let frames = split_folded_frames(stack);
        if frames.is_empty() {
            self.malformed_lines = self.malformed_lines.saturating_add(1);
            return;
        }
        self.parsed_lines = self.parsed_lines.saturating_add(1);
        self.stacks = self.stacks.saturating_add(1);
        self.total_weight = self.total_weight.saturating_add(weight);

        let canonical = self
            .disambiguator
            .canonicalize_stack(frames.iter().map(String::as_str));
        let domains = canonical
            .iter()
            .map(|frame| WasmFrameDomain::classify(frame))
            .collect::<Vec<_>>();
        let categories = domains
            .iter()
            .map(WasmFrameDomain::category)
            .collect::<Vec<_>>();

        if let Some(leaf) = domains.last() {
            self.exclusive.add(leaf.category(), weight);
        }
        self.record_inclusive(&categories, weight);
        self.record_guests(&canonical, &domains, weight);
        self.record_transitions(&categories, weight);
    }

    fn record_inclusive(&mut self, categories: &[WasmDomainCategory], weight: u64) {
        let mut seen = BTreeSet::new();
        for category in categories {
            if seen.insert(*category) {
                self.inclusive.add(*category, weight);
            }
        }
    }

    fn record_guests(&mut self, canonical: &[String], domains: &[WasmFrameDomain], weight: u64) {
        let leaf_module = domains.last().and_then(WasmFrameDomain::module_id);
        let mut stack_modules = BTreeSet::new();
        let mut stack_has_unsymbolized = false;
        for (frame, domain) in canonical.iter().zip(domains) {
            let WasmFrameDomain::GuestWasm { module_id } = domain else {
                continue;
            };
            let module = module_id.as_deref().unwrap_or(UNATTRIBUTED_MODULE);
            stack_modules.insert(module.to_owned());
            self.coverage.guest_frames = self.coverage.guest_frames.saturating_add(1);
            let entry = self.modules.entry(module.to_owned()).or_default();
            entry.guest_frames = entry.guest_frames.saturating_add(1);
            entry
                .functions
                .insert(canonical_guest_frame(frame, Some(module)));
            if find_function_token(frame).is_none() {
                entry.unsymbolized_frames = entry.unsymbolized_frames.saturating_add(1);
                stack_has_unsymbolized = true;
            }
        }
        for module in &stack_modules {
            let entry = self.modules.entry(module.clone()).or_default();
            entry.stacks = entry.stacks.saturating_add(1);
            entry.inclusive_weight = entry.inclusive_weight.saturating_add(weight);
            if leaf_module == Some(module.as_str()) {
                entry.exclusive_weight = entry.exclusive_weight.saturating_add(weight);
            }
        }
        if stack_has_unsymbolized {
            self.coverage.unsymbolized_guest_weight = self
                .coverage
                .unsymbolized_guest_weight
                .saturating_add(weight);
        }
    }

    fn record_transitions(&mut self, categories: &[WasmDomainCategory], weight: u64) {
        let mut stack_had_crossing = false;
        let mut boundary_kinds = BTreeSet::new();
        for pair in categories.windows(2) {
            if let Some(kind) = self.transitions.record(pair[0], pair[1], weight) {
                stack_had_crossing = true;
                boundary_kinds.insert(kind);
            }
        }
        for kind in boundary_kinds {
            let counts = self.transitions.get_mut(kind);
            counts.stacks = counts.stacks.saturating_add(1);
        }
        if stack_had_crossing {
            self.transitions.stacks_with_crossings =
                self.transitions.stacks_with_crossings.saturating_add(1);
        }
    }

    fn finish(mut self) -> WasmMixedSummary {
        self.coverage.guest_hooks_detected = self.coverage.guest_frames > 0;
        self.coverage.guest_weight = self.inclusive.guest_wasm;
        self.coverage.host_native_weight = self.inclusive.host_native;
        self.coverage.runtime_weight = self.inclusive.wasm_runtime;
        self.coverage.hostcall_weight = self.inclusive.hostcall_trampoline;
        self.coverage.unknown_weight = self.inclusive.unknown;
        self.coverage.modules_detected = self
            .modules
            .keys()
            .filter(|module| module.as_str() != UNATTRIBUTED_MODULE)
            .cloned()
            .collect();
        if !self.coverage.guest_hooks_detected {
            self.coverage.notes.push(
                "no guest profiling hooks detected; host-native and runtime evidence preserved"
                    .to_owned(),
            );
        }
        if self.coverage.unsymbolized_guest_weight > 0 {
            self.coverage
                .notes
                .push("guest frames without function symbols are reported separately".to_owned());
        }

        let mut guest_modules = self
            .modules
            .into_iter()
            .map(|(module_id, accumulator)| accumulator.into_weight(module_id))
            .collect::<Vec<_>>();
        guest_modules.sort_by(|left, right| {
            right
                .inclusive_weight
                .cmp(&left.inclusive_weight)
                .then_with(|| left.module_id.cmp(&right.module_id))
        });

        WasmMixedSummary {
            total_weight: self.total_weight,
            stacks: self.stacks,
            parsed_lines: self.parsed_lines,
            malformed_lines: self.malformed_lines,
            exclusive: self.exclusive,
            inclusive: self.inclusive,
            guest_modules,
            transitions: self.transitions,
            coverage: self.coverage,
        }
    }
}

#[derive(Default)]
struct ModuleAccumulator {
    inclusive_weight: u64,
    exclusive_weight: u64,
    guest_frames: u64,
    stacks: u64,
    unsymbolized_frames: u64,
    functions: BTreeSet<String>,
}

impl ModuleAccumulator {
    fn into_weight(self, module_id: String) -> WasmGuestModuleWeight {
        WasmGuestModuleWeight {
            module_id,
            inclusive_weight: self.inclusive_weight,
            exclusive_weight: self.exclusive_weight,
            guest_frames: self.guest_frames,
            stacks: self.stacks,
            unsymbolized_frames: self.unsymbolized_frames,
            functions: self.functions.into_iter().collect(),
        }
    }
}

fn parse_folded_line(line: &str) -> Option<(&str, u64)> {
    let (stack, count) = line.rsplit_once(' ')?;
    if stack.trim().is_empty() {
        return None;
    }
    Some((stack, count.parse().ok()?))
}

fn split_folded_frames(stack: &str) -> Vec<String> {
    let mut frames = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for character in stack.chars() {
        if escaped {
            if character != ';' {
                current.push('\\');
            }
            current.push(character);
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == ';' {
            frames.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    if escaped {
        current.push('\\');
    }
    frames.push(current);
    frames.retain(|frame| !frame.is_empty());
    frames
}

fn nearest_module<'a>(index: usize, positions: &[(usize, &'a str)]) -> Option<&'a str> {
    positions
        .iter()
        .min_by_key(|(position, _)| (position.abs_diff(index), usize::from(*position > index)))
        .map(|(_, module)| *module)
}

fn guest_function_label(frame: &str) -> String {
    if let Some(token) = find_function_token(frame) {
        return token;
    }
    if v8_module_id(frame).is_some() {
        return "<module>".to_owned();
    }
    let trimmed = frame.trim();
    if let Some((_, rest)) = trimmed.rsplit_once('!')
        && !rest.is_empty()
    {
        return rest.to_owned();
    }
    if let Some((_, rest)) = trimmed.rsplit_once("::")
        && !rest.is_empty()
    {
        return rest.to_owned();
    }
    if trimmed.is_empty() {
        "<guest>".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn find_function_token(frame: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for marker in ["wasm-function[", "wasm_function[", "function[", "func["] {
        let Some(start) = frame.find(marker) else {
            continue;
        };
        let after = &frame[start + marker.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !after[digits..].starts_with(']') {
            continue;
        }
        let end = start + marker.len() + digits + 1;
        if best
            .as_ref()
            .is_none_or(|(best_start, _)| start < *best_start)
        {
            best = Some((start, frame[start..end].to_owned()));
        }
    }
    best.map(|(_, token)| token)
}

fn has_guest_marker(text: &str) -> bool {
    if find_function_token(text).is_some() {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("wasm-function[")
        || lower.contains("wasm_function[")
        || lower == "wasm-function"
    {
        return true;
    }
    // Canonical module-only guest labels keep the module prefix but have no
    // function symbol of their own.
    let label = text.rsplit_once('!').map_or(text, |(_, label)| label);
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "<module>" | "<guest>" | "wasm-module" | "wasm"
    )
}

fn module_prefix(frame: &str) -> Option<String> {
    if let Some(module) = v8_module_id(frame) {
        return Some(module);
    }
    let trimmed = frame.trim();
    if let Some((prefix, rest)) = trimmed.rsplit_once('!')
        && has_guest_marker(rest)
    {
        return clean_module(prefix);
    }
    let mut search_end = trimmed.len();
    while let Some(index) = trimmed[..search_end].rfind("::") {
        let prefix = &trimmed[..index];
        let rest = &trimmed[index + 2..];
        if has_guest_marker(rest) {
            return clean_module(prefix);
        }
        search_end = index;
    }
    None
}

fn clean_module(prefix: &str) -> Option<String> {
    let module = prefix.trim().trim_matches('"').trim_matches('\'').trim();
    let module = module
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(module);
    (!module.is_empty()).then(|| module.to_owned())
}

fn v8_module_id(frame: &str) -> Option<String> {
    let lower = frame.to_ascii_lowercase();
    let start = lower.find("wasm://wasm/")?;
    let rest = &frame[start + "wasm://wasm/".len()..];
    let module = rest.split('/').next().unwrap_or(rest).trim();
    (!module.is_empty()).then(|| module.to_owned())
}

fn is_unknown_marker(lower: &str) -> bool {
    matches!(
        lower,
        "" | "?"
            | "??"
            | "unknown"
            | "[unknown]"
            | "<unknown>"
            | "(unknown)"
            | "[failed to unwind]"
    ) || lower.starts_with("[unknown")
}

fn is_hostcall_trampoline(lower: &str) -> bool {
    [
        "hostcall",
        "host_call",
        "host-call",
        "hostcall_trampoline",
        "trampoline",
        "wasm_to_host",
        "wasm-to-host",
        "host_to_wasm",
        "host-to-wasm",
        "call_host",
        "call_import",
        "import_trampoline",
        "array_call",
        "enter_wasm",
        "exit_wasm",
        "resume_wasm",
        "invoke_wasm",
        "wasm_trampoline",
        "builtin_trampoline",
        "dynamic_trampoline",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

fn is_wasm_runtime(lower: &str) -> bool {
    [
        "wasmtime",
        "cranelift",
        "winch",
        "wasmer",
        "wasmedge",
        "wasm-edge",
        "wasm_runtime",
        "wasm-runtime",
        "wasm_engine",
        "wasm-engine",
        "wasm_vm",
        "wasm-vm",
        "wasm_store",
        "wasm-store",
        "wasm_compiler",
        "wasm-compiler",
        "vmctx",
        "jit_code",
        "v8::internal::wasm",
        "v8::wasm",
        "wasm::engine",
        "wasm::store",
        "wasm::instance",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

fn is_host_native(lower: &str, frame: &str) -> bool {
    const HOST_PREFIXES: &[&str] = &[
        "libc",
        "libsystem",
        "dyld",
        "pthread",
        "_platform",
        "mach_",
        "__",
        "std::",
        "core::",
        "alloc::",
        "tokio::",
        "ld-linux",
        "libc++",
        "libstdc++",
        "[kernel",
        "kernel.kallsyms",
    ];
    const HOST_WORDS: &[&str] = &[
        "malloc", "calloc", "realloc", "free", "memcpy", "memset", "syscall", "main", "start",
    ];

    if lower.starts_with("0x") || frame.contains("+0x") {
        return true;
    }
    if HOST_PREFIXES.iter().any(|prefix| lower.contains(prefix)) {
        return true;
    }
    if HOST_WORDS.iter().any(|word| {
        lower
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|part| part == *word)
    }) {
        return true;
    }
    let extension = lower.rsplit_once('.').map(|(_, extension)| extension);
    extension.is_some_and(|extension| extension == "dylib" || extension == "so")
        || (frame.contains("::") && !lower.contains("wasm"))
}

#[allow(clippy::cast_precision_loss)] // Rendered percentages are approximate.
fn percent(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        100.0 * part as f64 / total as f64
    }
}
