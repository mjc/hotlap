//! WebAssembly runtime detection, launch planning, and guest-profile folding.
//!
//! The guest (`guest_wasm`) and host (`host_cpu`) lanes measure different
//! populations. Guest samples come from the Wasmtime guest profiler; host
//! samples come from `perf`/`xctrace`. They are kept in separate structs and
//! never added together.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backends::BackendResult;

/// Artifact name for folded guest WebAssembly stacks.
pub const WASM_GUEST_FOLDED_ARTIFACT: &str = "stacks.wasm.guest.folded";
/// Folded-stack root frame for the guest lane.
pub const WASM_GUEST_LANE: &str = "guest_wasm";
/// Folded-stack root frame for the host CPU lane.
pub const WASM_HOST_CPU_LANE: &str = "host_cpu";
/// Unit for guest samples: profiler samples, not nanoseconds.
pub const WASM_GUEST_UNIT: &str = "samples";
/// Scope note shared by guest summaries.
pub const WASM_GUEST_SCOPE_NOTE: &str = "counts guest WebAssembly samples from the Wasmtime guest profiler; never sum with host CPU samples or native perf weights";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmRuntimeKind {
    Wasmtime,
    Wasmer,
    WasmEdge,
    #[default]
    Unknown,
}

impl WasmRuntimeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wasmtime => "wasmtime",
            Self::Wasmer => "wasmer",
            Self::WasmEdge => "wasmedge",
            Self::Unknown => "unknown",
        }
    }
}

/// Evidence gathered from a command line.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WasmRuntimeDetection {
    pub kind: WasmRuntimeKind,
    pub program: Option<String>,
    pub subcommand: Option<String>,
    pub precompiled: bool,
    pub component_model: bool,
    pub modules: Vec<String>,
}

impl WasmRuntimeDetection {
    /// Returns `true` when the command line mentions a WebAssembly runtime,
    /// module, or precompiled artifact.
    #[must_use]
    pub fn is_wasm(&self) -> bool {
        self.kind != WasmRuntimeKind::Unknown
            || !self.modules.is_empty()
            || self.precompiled
            || self.component_model
    }

    #[must_use]
    pub fn module_count(&self) -> usize {
        self.modules.len()
    }
}

fn runtime_kind_for_program(arg: &str) -> WasmRuntimeKind {
    let file_name = Path::new(arg)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(arg);
    let stem = file_name.strip_suffix(".exe").unwrap_or(file_name);
    match stem {
        "wasmtime" => WasmRuntimeKind::Wasmtime,
        "wasmer" => WasmRuntimeKind::Wasmer,
        "wasmedge" => WasmRuntimeKind::WasmEdge,
        _ => WasmRuntimeKind::Unknown,
    }
}

fn is_wasm_module_arg(arg: &str) -> bool {
    Path::new(arg)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "wasm" | "wat" | "cwasm"
            )
        })
}

fn mentions_component_model(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.contains("component-model")
        || lower.contains("component_model")
        || lower.ends_with(".component.wasm")
        || lower.ends_with(".component.wat")
}

/// Detects the WebAssembly runtime and the relevant launch metadata from a
/// command line. It never executes the command.
#[must_use]
pub fn detect_wasm_runtime(command: &[String]) -> WasmRuntimeDetection {
    let mut detection = WasmRuntimeDetection::default();
    let mut runtime_index = None;
    for (index, arg) in command.iter().enumerate() {
        let kind = runtime_kind_for_program(arg);
        if kind != WasmRuntimeKind::Unknown {
            detection.kind = kind;
            detection.program = Some(arg.clone());
            runtime_index = Some(index);
            break;
        }
    }

    for arg in command {
        if is_wasm_module_arg(arg) {
            if arg.to_ascii_lowercase().ends_with(".cwasm") {
                detection.precompiled = true;
            }
            detection.modules.push(arg.clone());
        }
        if arg == "--allow-precompiled" {
            detection.precompiled = true;
        }
        if mentions_component_model(arg) {
            detection.component_model = true;
        }
    }

    if let Some(index) = runtime_index {
        detection.subcommand = command
            .iter()
            .skip(index + 1)
            .find(|arg| matches!(arg.as_str(), "run" | "serve"))
            .cloned();
    }
    detection
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasmHostOs {
    Linux,
    Macos,
    Other,
}

impl WasmHostOs {
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmHostCpuSource {
    Perf,
    Xctrace,
    #[default]
    None,
}

impl WasmHostCpuSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Perf => "perf",
            Self::Xctrace => "xctrace",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmGuestSource {
    /// Wasmtime's epoch-based guest profiler.
    GuestProfiler,
    #[default]
    None,
}

impl WasmGuestSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GuestProfiler => "wasmtime_guest_profiler",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WasmtimeLaunchInputs<'a> {
    pub command: &'a [String],
    pub host_os: WasmHostOs,
    pub perf_available: bool,
    pub guest_profile_path: Option<&'a Path>,
}

impl Default for WasmtimeLaunchInputs<'_> {
    fn default() -> Self {
        Self {
            command: &[],
            host_os: WasmHostOs::current(),
            perf_available: false,
            guest_profile_path: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WasmtimeLaunchPlan {
    pub runtime: WasmRuntimeKind,
    pub command: Vec<String>,
    pub preserved_profile: Option<String>,
    pub injected_profile: Option<String>,
    pub host_cpu: WasmHostCpuSource,
    pub guest_wasm: WasmGuestSource,
    pub notes: Vec<String>,
}

impl WasmtimeLaunchPlan {
    /// The effective `--profile` value, whether user supplied or injected.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        self.preserved_profile
            .as_deref()
            .or(self.injected_profile.as_deref())
    }

    #[must_use]
    pub fn injected(&self) -> bool {
        self.injected_profile.is_some()
    }
}

fn existing_profile_arg(command: &[String]) -> Option<String> {
    let mut iter = command.iter();
    while let Some(arg) = iter.next() {
        if arg == "--profile" {
            return iter.next().cloned();
        }
        if let Some(value) = arg.strip_prefix("--profile=") {
            return Some(value.to_owned());
        }
    }
    None
}

fn insert_profile_arg(command: &[String], profile: &str) -> Vec<String> {
    let mut planned = command.to_vec();
    let Some(program_index) = planned
        .iter()
        .position(|arg| runtime_kind_for_program(arg) == WasmRuntimeKind::Wasmtime)
    else {
        return planned;
    };
    let subcommand_index = planned
        .iter()
        .enumerate()
        .skip(program_index + 1)
        .find(|(_, arg)| matches!(arg.as_str(), "run" | "serve"))
        .map(|(index, _)| index);
    let insert_at = subcommand_index.map_or(program_index + 1, |index| index + 1);
    planned.insert(insert_at, format!("--profile={profile}"));
    planned
}

fn lanes_for_profile(
    profile: &str,
    inputs: &WasmtimeLaunchInputs<'_>,
) -> (WasmHostCpuSource, WasmGuestSource) {
    let lower = profile.to_ascii_lowercase();
    let guest = if lower.contains("guest") {
        WasmGuestSource::GuestProfiler
    } else {
        WasmGuestSource::None
    };
    let host = if lower.contains("jitdump") || lower.contains("perfmap") {
        match inputs.host_os {
            WasmHostOs::Linux if inputs.perf_available => WasmHostCpuSource::Perf,
            WasmHostOs::Macos => WasmHostCpuSource::Xctrace,
            _ => WasmHostCpuSource::None,
        }
    } else if lower.contains("guest") && inputs.host_os == WasmHostOs::Macos {
        WasmHostCpuSource::Xctrace
    } else {
        WasmHostCpuSource::None
    };
    (host, guest)
}

/// Plans Wasmtime launch arguments without destroying user intent.
///
/// A user-supplied `--profile` (space or `=` form) is always preserved. On
/// Linux Hot Lap injects `--profile=jitdump` when `perf` is available and falls
/// back to `--profile=guest` otherwise. On macOS it injects
/// `--profile=guest,<path>` so the `xctrace` host lane can run alongside the
/// portable epoch guest sampler.
#[must_use]
pub fn plan_wasmtime_launch(inputs: &WasmtimeLaunchInputs<'_>) -> WasmtimeLaunchPlan {
    let detection = detect_wasm_runtime(inputs.command);
    let preserved = existing_profile_arg(inputs.command);
    let mut plan = WasmtimeLaunchPlan {
        runtime: detection.kind,
        command: inputs.command.to_vec(),
        preserved_profile: preserved.clone(),
        injected_profile: None,
        host_cpu: WasmHostCpuSource::None,
        guest_wasm: WasmGuestSource::None,
        notes: Vec::new(),
    };

    if detection.kind != WasmRuntimeKind::Wasmtime {
        plan.notes
            .push("no Wasmtime invocation detected; leaving the command unchanged".to_owned());
        return plan;
    }

    if let Some(profile) = preserved {
        let (host, guest) = lanes_for_profile(&profile, inputs);
        plan.host_cpu = host;
        plan.guest_wasm = guest;
        plan.notes.push(format!(
            "preserved user-supplied --profile={profile}; Hot Lap never overwrites it"
        ));
        return plan;
    }

    let profile = match inputs.host_os {
        WasmHostOs::Linux if inputs.perf_available => {
            plan.notes
                .push("injected --profile=jitdump for host CPU sampling through perf".to_owned());
            "jitdump".to_owned()
        }
        WasmHostOs::Linux => {
            plan.notes.push(
                "perf is unavailable; fell back to --profile=guest for portable epoch guest sampling"
                    .to_owned(),
            );
            "guest".to_owned()
        }
        WasmHostOs::Macos => {
            let path = inputs.guest_profile_path.map_or_else(
                || "wasmtime-guest-profile.json".to_owned(),
                |path| path.display().to_string(),
            );
            plan.notes.push(
                "injected --profile=guest,<path> so xctrace host sampling pairs with portable epoch guest sampling"
                    .to_owned(),
            );
            format!("guest,{path}")
        }
        WasmHostOs::Other => {
            plan.notes.push(
                "Wasmtime profiling strategy is only implemented for Linux and macOS; leaving the command unchanged"
                    .to_owned(),
            );
            return plan;
        }
    };

    plan.command = insert_profile_arg(inputs.command, &profile);
    let (host, guest) = lanes_for_profile(&profile, inputs);
    plan.host_cpu = host;
    plan.guest_wasm = guest;
    plan.injected_profile = Some(profile);
    plan
}

/// Structured guest-profile summary. Sample fields are separate denominators
/// and must not be added to host CPU counts.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WasmGuestSummary {
    pub source: String,
    pub runtime: WasmRuntimeKind,
    pub unit: &'static str,
    pub total_samples: u64,
    pub attributed_samples: u64,
    pub unattributed_samples: u64,
    pub threads: u64,
    pub distinct_stacks: u64,
    pub functions: u64,
    pub modules: Vec<String>,
    pub component_model: bool,
    pub interval_us: Option<u64>,
    pub sample_time_us: u64,
    pub note: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WasmGuestProfile {
    pub summary: WasmGuestSummary,
    pub folded: String,
}

impl WasmGuestProfile {
    #[must_use]
    pub const fn folded_artifact_name(&self) -> &'static str {
        WASM_GUEST_FOLDED_ARTIFACT
    }

    #[must_use]
    pub fn folded_line_count(&self) -> usize {
        self.folded.lines().count()
    }
}

/// Dual-lane container. `guest_wasm` and `host_cpu` stay separate because their
/// units and populations are not comparable.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WasmDualLaneSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_wasm: Option<WasmGuestSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_cpu: Option<WasmHostCpuSummary>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WasmHostCpuSummary {
    pub source: String,
    pub unit: &'static str,
    pub samples: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folded: Option<String>,
}

impl WasmDualLaneSummary {
    #[must_use]
    pub fn guest_samples(&self) -> Option<u64> {
        self.guest_wasm.as_ref().map(|guest| guest.total_samples)
    }

    #[must_use]
    pub fn host_samples(&self) -> Option<u64> {
        self.host_cpu.as_ref().map(|host| host.samples)
    }

    /// Returns each lane's unit separately. There is deliberately no combined
    /// total: guest samples and host CPU weights are different denominators.
    #[must_use]
    pub fn lane_units(&self) -> (Option<&'static str>, Option<&'static str>) {
        (
            self.guest_wasm.as_ref().map(|guest| guest.unit),
            self.host_cpu.as_ref().map(|host| host.unit),
        )
    }
}

struct JsonTable<'a> {
    schema: Vec<String>,
    rows: Vec<&'a Value>,
    columns: Option<&'a serde_json::Map<String, Value>>,
    len: usize,
}

impl<'a> JsonTable<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        match value {
            Value::Object(object) => {
                if let Some(rows) = object.get("data").and_then(Value::as_array) {
                    let schema = parse_schema(object.get("schema"));
                    return Some(Self {
                        schema,
                        rows: rows.iter().collect(),
                        columns: None,
                        len: rows.len(),
                    });
                }
                let len = object
                    .get("length")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
                    .or_else(|| {
                        object
                            .values()
                            .find_map(|value| value.as_array().map(Vec::len))
                    })?;
                if object.values().any(Value::is_array) {
                    Some(Self {
                        schema: Vec::new(),
                        rows: Vec::new(),
                        columns: Some(object),
                        len,
                    })
                } else {
                    None
                }
            }
            Value::Array(rows) => Some(Self {
                schema: Vec::new(),
                rows: rows.iter().collect(),
                columns: None,
                len: rows.len(),
            }),
            _ => None,
        }
    }

    fn value_at(&self, row_index: usize, name: &str) -> Option<&'a Value> {
        if let Some(columns) = self.columns {
            return columns.get(name)?.as_array()?.get(row_index);
        }
        let row = self.rows.get(row_index)?;
        if let Value::Object(object) = row
            && let Some(value) = object.get(name)
        {
            return Some(value);
        }
        let index = self.schema.iter().position(|field| field == name)?;
        match row {
            Value::Array(values) => values.get(index),
            _ => None,
        }
    }

    fn u64_at(&self, row_index: usize, name: &str) -> Option<u64> {
        value_as_u64(self.value_at(row_index, name)?)
    }

    fn string_at(&self, row_index: usize, name: &str, strings: &[String]) -> Option<String> {
        let resolved = resolve_string(self.value_at(row_index, name)?, strings);
        (!resolved.is_empty()).then_some(resolved)
    }

    fn first_string_at(
        &self,
        row_index: usize,
        names: &[&str],
        strings: &[String],
    ) -> Option<String> {
        names
            .iter()
            .find_map(|name| self.string_at(row_index, name, strings))
    }
}

fn parse_schema(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        Some(Value::Object(map)) => {
            let mut indexed: Vec<(u64, String)> = map
                .iter()
                .filter_map(|(name, index)| Some((index.as_u64()?, name.clone())))
                .collect();
            indexed.sort_by_key(|(index, _)| *index);
            let length = indexed
                .last()
                .map_or(0, |(index, _)| usize::try_from(*index + 1).unwrap_or(0));
            let mut schema = vec![String::new(); length];
            for (index, name) in indexed {
                if let Ok(index) = usize::try_from(index)
                    && let Some(slot) = schema.get_mut(index)
                {
                    *slot = name;
                }
            }
            schema
        }
        _ => Vec::new(),
    }
}

fn value_as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn value_as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        Value::Number(number) => number.as_u64().map(|value| value != 0),
        _ => None,
    }
}

fn resolve_string(value: &Value, strings: &[String]) -> String {
    match value {
        Value::String(text) => {
            if let Ok(index) = text.parse::<usize>()
                && let Some(resolved) = strings.get(index)
            {
                return resolved.clone();
            }
            text.clone()
        }
        Value::Number(number) => number
            .as_u64()
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| strings.get(index))
            .cloned()
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn parse_string_table(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map_or_else(String::new, ToOwned::to_owned))
            .collect(),
        Some(Value::Object(object)) => object
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map_or_else(String::new, ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug, Default)]
struct FuncEntry {
    name: String,
    module: Option<String>,
    component: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct FrameEntry {
    func: Option<usize>,
    name: Option<String>,
    module: Option<String>,
    component: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct StackEntry {
    frame: Option<usize>,
    prefix: Option<usize>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ResolvedFrame {
    label: String,
    function: String,
    module: Option<String>,
    component: Option<String>,
}

struct FrameResolver {
    funcs: Vec<FuncEntry>,
    frames: Vec<FrameEntry>,
    stacks: Vec<StackEntry>,
    uses_null_prefix: bool,
}

impl FrameResolver {
    fn build(thread: &Value, root: &Value) -> Self {
        let strings = parse_string_table(
            thread
                .get("stringTable")
                .or_else(|| thread.get("stringArray"))
                .or_else(|| root.get("stringTable"))
                .or_else(|| root.get("stringArray")),
        );
        let resources = table_for(thread, root, "resourceTable")
            .and_then(JsonTable::parse)
            .map(|table| {
                (0..table.len)
                    .map(|row_index| table.string_at(row_index, "name", &strings))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let funcs = table_for(thread, root, "funcTable")
            .and_then(JsonTable::parse)
            .map(|table| {
                (0..table.len)
                    .map(|row_index| {
                        let module = if resources.is_empty() {
                            table.first_string_at(
                                row_index,
                                &["resource", "module", "library", "fileName"],
                                &strings,
                            )
                        } else {
                            table
                                .u64_at(row_index, "resource")
                                .and_then(|idx| usize::try_from(idx).ok())
                                .and_then(|idx| resources.get(idx).and_then(Clone::clone))
                                .or_else(|| {
                                    table.first_string_at(
                                        row_index,
                                        &["module", "library", "fileName"],
                                        &strings,
                                    )
                                })
                        };
                        FuncEntry {
                            name: table
                                .first_string_at(
                                    row_index,
                                    &["name", "functionName", "function", "symbol"],
                                    &strings,
                                )
                                .unwrap_or_else(|| "<unknown>".to_owned()),
                            module,
                            component: table.first_string_at(
                                row_index,
                                &["component", "componentName"],
                                &strings,
                            ),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let frames = table_for(thread, root, "frameTable")
            .and_then(JsonTable::parse)
            .map(|table| {
                (0..table.len)
                    .map(|row_index| FrameEntry {
                        func: table
                            .u64_at(row_index, "func")
                            .or_else(|| table.u64_at(row_index, "function"))
                            .and_then(|index| usize::try_from(index).ok()),
                        name: table.first_string_at(row_index, &["name", "funcName"], &strings),
                        module: table.first_string_at(row_index, &["module", "resource"], &strings),
                        component: table.first_string_at(
                            row_index,
                            &["component", "componentName"],
                            &strings,
                        ),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (stacks, uses_null_prefix) = parse_stack_table(table_for(thread, root, "stackTable"));
        Self {
            funcs,
            frames,
            stacks,
            uses_null_prefix,
        }
    }

    fn resolve(&self, stack_id: u64) -> Vec<ResolvedFrame> {
        let Ok(stack_id) = usize::try_from(stack_id) else {
            return Vec::new();
        };
        if !self.stacks.is_empty() {
            return self.resolve_stack_chain(stack_id);
        }
        if stack_id < self.frames.len() {
            return self.resolve_frame(stack_id).into_iter().collect();
        }
        if stack_id < self.funcs.len() {
            return self.resolve_func(stack_id).into_iter().collect();
        }
        Vec::new()
    }

    fn resolve_stack_chain(&self, stack_id: usize) -> Vec<ResolvedFrame> {
        let mut frames = Vec::new();
        let mut visited = BTreeSet::new();
        let mut current = Some(stack_id);
        while let Some(index) = current {
            if !visited.insert(index) {
                break;
            }
            let Some(entry) = self.stacks.get(index) else {
                break;
            };
            if let Some(frame) = entry.frame
                && let Some(resolved) = self.resolve_frame(frame)
            {
                frames.push(resolved);
            }
            current = if self.uses_null_prefix {
                entry.prefix
            } else {
                entry.prefix.filter(|prefix| *prefix != 0)
            };
        }
        frames.reverse();
        frames
    }

    fn resolve_frame(&self, frame_id: usize) -> Option<ResolvedFrame> {
        let frame = self.frames.get(frame_id)?;
        let func = frame.func.and_then(|index| self.funcs.get(index));
        let function = frame
            .name
            .clone()
            .or_else(|| func.map(|entry| entry.name.clone()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let module = frame
            .module
            .clone()
            .or_else(|| func.and_then(|entry| entry.module.clone()));
        let component = frame
            .component
            .clone()
            .or_else(|| func.and_then(|entry| entry.component.clone()));
        Some(ResolvedFrame {
            label: format_wasm_frame(component.as_deref(), module.as_deref(), &function),
            function,
            module,
            component,
        })
    }

    fn resolve_func(&self, func_id: usize) -> Option<ResolvedFrame> {
        let func = self.funcs.get(func_id)?;
        Some(ResolvedFrame {
            label: format_wasm_frame(
                func.component.as_deref(),
                func.module.as_deref(),
                &func.name,
            ),
            function: func.name.clone(),
            module: func.module.clone(),
            component: func.component.clone(),
        })
    }
}

fn parse_stack_table(value: Option<&Value>) -> (Vec<StackEntry>, bool) {
    let mut uses_null_prefix = false;
    let stacks = value
        .and_then(JsonTable::parse)
        .map(|table| {
            (0..table.len)
                .map(|row_index| {
                    let raw_prefix = table.value_at(row_index, "prefix");
                    if raw_prefix.is_some_and(Value::is_null) {
                        uses_null_prefix = true;
                    }
                    StackEntry {
                        frame: table
                            .u64_at(row_index, "frame")
                            .and_then(|index| usize::try_from(index).ok()),
                        prefix: raw_prefix
                            .and_then(value_as_u64)
                            .and_then(|index| usize::try_from(index).ok()),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    (stacks, uses_null_prefix)
}

fn table_for<'a>(thread: &'a Value, root: &'a Value, key: &str) -> Option<&'a Value> {
    thread.get(key).or_else(|| root.get(key))
}

fn format_wasm_frame(component: Option<&str>, module: Option<&str>, function: &str) -> String {
    let function = if function.is_empty() {
        "<unknown>"
    } else {
        function
    };
    let component = component.filter(|name| !name.is_empty());
    let module = module.filter(|name| !name.is_empty());
    match (component, module) {
        (Some(component), Some(module)) => {
            if function.starts_with(&format!("{component}::{module}::")) {
                function.to_owned()
            } else if function.starts_with(&format!("{module}::")) {
                format!("{component}::{function}")
            } else {
                format!("{component}::{module}::{function}")
            }
        }
        (Some(component), None) => {
            if function.starts_with(&format!("{component}::")) {
                function.to_owned()
            } else {
                format!("{component}::{function}")
            }
        }
        (None, Some(module)) => {
            if function.starts_with(&format!("{module}::")) {
                function.to_owned()
            } else {
                format!("{module}::{function}")
            }
        }
        (None, None) => function.to_owned(),
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct SampleRow {
    stack: Option<u64>,
    time_ms: Option<f64>,
}

fn sample_rows(samples: &Value) -> Vec<SampleRow> {
    match samples {
        Value::Array(items) => items.iter().filter_map(sample_from_value).collect(),
        Value::Object(object) => {
            if let Some(data) = object.get("data").and_then(Value::as_array) {
                let schema = parse_schema(object.get("schema"));
                return data
                    .iter()
                    .map(|row| sample_from_row(row, &schema))
                    .collect();
            }
            if let Some(stacks) = object.get("stack").and_then(Value::as_array) {
                let times = object.get("time").and_then(Value::as_array);
                let length = object
                    .get("length")
                    .and_then(Value::as_u64)
                    .and_then(|length| usize::try_from(length).ok())
                    .unwrap_or(stacks.len())
                    .min(stacks.len());
                return (0..length)
                    .map(|index| SampleRow {
                        stack: stacks.get(index).and_then(value_as_u64),
                        time_ms: times
                            .and_then(|times| times.get(index))
                            .and_then(value_as_f64),
                    })
                    .collect();
            }
            sample_from_object(object).into_iter().collect()
        }
        Value::Number(_) | Value::String(_) => sample_from_value(samples).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn sample_from_value(value: &Value) -> Option<SampleRow> {
    match value {
        Value::Number(_) | Value::String(_) => Some(SampleRow {
            stack: value_as_u64(value),
            time_ms: None,
        }),
        Value::Object(object) => sample_from_object(object),
        Value::Array(values) => Some(SampleRow {
            stack: values.first().and_then(value_as_u64),
            time_ms: values.get(1).and_then(value_as_f64),
        }),
        _ => None,
    }
}

fn sample_from_row(row: &Value, schema: &[String]) -> SampleRow {
    match row {
        Value::Object(object) => sample_from_object(object).unwrap_or_default(),
        Value::Array(values) => SampleRow {
            stack: field_index(schema, "stack")
                .or_else(|| field_index(schema, "nodeId"))
                .and_then(|index| values.get(index))
                .and_then(value_as_u64)
                .or_else(|| values.first().and_then(value_as_u64)),
            time_ms: field_index(schema, "time")
                .or_else(|| field_index(schema, "timeDelta"))
                .and_then(|index| values.get(index))
                .and_then(value_as_f64),
        },
        _ => sample_from_value(row).unwrap_or_default(),
    }
}

fn field_index(schema: &[String], name: &str) -> Option<usize> {
    schema.iter().position(|field| field == name)
}

fn sample_from_object(object: &serde_json::Map<String, Value>) -> Option<SampleRow> {
    let stack = object
        .get("stack")
        .or_else(|| object.get("nodeId"))
        .or_else(|| object.get("frame"))
        .and_then(value_as_u64);
    let time_ms = object
        .get("time")
        .or_else(|| object.get("timeDelta"))
        .or_else(|| object.get("delta"))
        .and_then(value_as_f64);
    if stack.is_none() && time_ms.is_none() {
        return None;
    }
    Some(SampleRow { stack, time_ms })
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn millis_to_micros(millis: f64) -> u64 {
    if !millis.is_finite() || millis <= 0.0 {
        return 0;
    }
    (millis * 1000.0).round() as u64
}

#[derive(Default)]
struct ThreadSamples {
    samples_seen: u64,
    attributed: u64,
    unattributed: u64,
    sample_time_us: u64,
    folded: BTreeMap<String, u64>,
    functions: BTreeSet<String>,
    modules: BTreeSet<String>,
    component_model: bool,
}

impl ThreadSamples {
    fn merge(&mut self, other: Self) {
        self.samples_seen += other.samples_seen;
        self.attributed += other.attributed;
        self.unattributed += other.unattributed;
        self.sample_time_us += other.sample_time_us;
        for (stack, count) in other.folded {
            *self.folded.entry(stack).or_insert(0) += count;
        }
        self.functions.extend(other.functions);
        self.modules.extend(other.modules);
        self.component_model |= other.component_model;
    }
}

fn parse_thread_samples(thread: &Value, root: &Value, thread_name: &str) -> ThreadSamples {
    let Some(samples) = thread.get("samples") else {
        return ThreadSamples::default();
    };
    let resolver = FrameResolver::build(thread, root);
    collect_samples(samples, &resolver, thread_name)
}

fn collect_samples(samples: &Value, resolver: &FrameResolver, thread_name: &str) -> ThreadSamples {
    let mut parsed = ThreadSamples::default();
    for sample in sample_rows(samples) {
        parsed.samples_seen += 1;
        parsed.sample_time_us += millis_to_micros(sample.time_ms.unwrap_or(0.0));
        let frames = sample
            .stack
            .map_or_else(Vec::new, |stack| resolver.resolve(stack));
        if frames.is_empty() {
            parsed.unattributed += 1;
            continue;
        }
        parsed.attributed += 1;
        let mut stack = String::from(WASM_GUEST_LANE);
        stack.push(';');
        stack.push_str(&crate::folded::escape_frame(thread_name));
        for frame in &frames {
            stack.push(';');
            stack.push_str(&crate::folded::escape_frame(&frame.label));
            parsed.functions.insert(frame.function.clone());
            if let Some(module) = &frame.module {
                parsed.modules.insert(module.clone());
            }
            if let Some(component) = &frame.component {
                parsed.component_model = true;
                parsed.modules.insert(component.clone());
            }
        }
        *parsed.folded.entry(stack).or_insert(0) += 1;
    }
    parsed
}

fn meta_bool(meta: Option<&Value>, names: &[&str]) -> bool {
    let Some(Value::Object(object)) = meta else {
        return false;
    };
    names
        .iter()
        .any(|name| object.get(*name).and_then(value_as_bool).unwrap_or(false))
}

fn meta_u64(meta: Option<&Value>, name: &str) -> Option<u64> {
    let Value::Object(object) = meta? else {
        return None;
    };
    object.get(name).and_then(value_as_u64)
}

/// Parses Wasmtime's guest profiler JSON (Firefox/Chrome-style tables) into
/// folded stacks and a structured summary.
///
/// # Errors
///
/// Returns an error when `json` is not valid JSON or is not a profile object.
pub fn parse_wasmtime_guest_profile(json: &str) -> BackendResult<WasmGuestProfile> {
    let root: Value = serde_json::from_str(json)?;
    if !root.is_object() {
        return Err("Wasmtime guest profile must be a JSON object".into());
    }

    let meta = root.get("meta");
    let mut aggregate = ThreadSamples::default();
    let mut threads = 0u64;
    let mut any_thread_samples = false;

    if let Some(items) = root.get("threads").and_then(Value::as_array) {
        for thread in items {
            threads += 1;
            if thread.get("samples").is_none() {
                continue;
            }
            any_thread_samples = true;
            let name = thread
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("main");
            aggregate.merge(parse_thread_samples(thread, &root, name));
        }
    }

    if !any_thread_samples {
        threads = threads.max(1);
        if let Some(samples) = root.get("samples") {
            let resolver = FrameResolver::build(&root, &root);
            aggregate.merge(collect_samples(samples, &resolver, "main"));
        }
    }

    let mut folded = String::new();
    for (stack, count) in &aggregate.folded {
        let _ = writeln!(folded, "{stack} {count}");
    }

    let mut modules: Vec<String> = aggregate.modules.into_iter().collect();
    modules.sort();

    let summary = WasmGuestSummary {
        source: "wasmtime_guest_profile".to_owned(),
        runtime: WasmRuntimeKind::Wasmtime,
        unit: WASM_GUEST_UNIT,
        total_samples: aggregate.samples_seen,
        attributed_samples: aggregate.attributed,
        unattributed_samples: aggregate.unattributed,
        threads,
        distinct_stacks: u64::try_from(aggregate.folded.len()).unwrap_or(u64::MAX),
        functions: u64::try_from(aggregate.functions.len()).unwrap_or(u64::MAX),
        modules,
        component_model: aggregate.component_model
            || meta_bool(
                meta,
                &["componentModel", "component_model", "hasComponentModel"],
            ),
        interval_us: meta_u64(meta, "interval").map(|interval_ms| interval_ms * 1000),
        sample_time_us: aggregate.sample_time_us,
        note: WASM_GUEST_SCOPE_NOTE,
    };

    Ok(WasmGuestProfile { summary, folded })
}
