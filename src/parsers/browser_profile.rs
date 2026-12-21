//! Offline parsers for browser CPU profiles.
//!
//! The parsers accept Chrome `DevTools` `.cpuprofile` files, Chrome Trace JSON
//! (a bare event array or `{ "traceEvents": [...] }`), and processed Firefox
//! Profiler JSON. Every format is normalized into per-thread or per-worker
//! folded stacks plus a structured summary.
//!
//! WASM frames stay readable without a symbol server. A caller can plug in a
//! [`WasmFrameResolver`] (for example an adapter over Hot Lap's WASM debug
//! index) to replace `wasm://wasm/<hash>:func[N]+0xOFFSET` frames with resolved
//! source sites. Unresolved frames are preserved verbatim and their sample
//! share is reported in the summary.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::folded::escape_frame;

/// Maximum parent or prefix chain length followed while rebuilding a stack.
const MAX_STACK_DEPTH: usize = 100_000;

/// Detected browser profile format.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserProfileFormat {
    /// Chrome `DevTools` `.cpuprofile` JSON.
    ChromeCpuProfile,
    /// Chrome Trace JSON, either a bare event array or `{ "traceEvents": [...] }`.
    ChromeTrace,
    /// Processed Firefox Profiler JSON.
    FirefoxProfiler,
}

impl BrowserProfileFormat {
    /// Short stable name used in summaries and artifact metadata.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChromeCpuProfile => "chrome_cpuprofile",
            Self::ChromeTrace => "chrome_trace",
            Self::FirefoxProfiler => "firefox_profiler",
        }
    }
}

/// Unit of a folded stack's count column.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleWeightKind {
    /// Microseconds derived from `timeDeltas`, trace durations, or Firefox times.
    TimeMicroseconds,
    /// One unit per sample or per recorded hit.
    Hits,
    /// Lanes in the same profile use different units.
    Mixed,
}

impl SampleWeightKind {
    /// Short stable name used in summaries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TimeMicroseconds => "time_microseconds",
            Self::Hits => "hits",
            Self::Mixed => "mixed",
        }
    }

    /// Unit suffix for the folded count column.
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::TimeMicroseconds => "us",
            Self::Hits => "hits",
            Self::Mixed => "units",
        }
    }

    fn merge(current: Option<Self>, next: Self) -> Self {
        match current {
            None => next,
            Some(existing) if existing == next => existing,
            Some(_) => Self::Mixed,
        }
    }
}

/// A parsed WASM frame reference.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WasmFrame {
    /// Module hash or URL tail, for example `0123abcd` from `wasm://wasm/0123abcd`.
    pub module: String,
    /// Function index when the frame names one (`func[N]` or `wasm-function[N]`).
    pub function_index: Option<u32>,
    /// Bytecode offset when the frame carries one, in bytes.
    pub bytecode_offset: Option<u64>,
    /// Original frame text, preserved for unresolved output.
    pub raw: String,
}

/// A resolved WASM source location.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedWasmSite {
    /// Module hash or URL the site belongs to.
    pub module: String,
    /// Demangled or source function name.
    pub function_name: String,
    /// Source file, when known.
    pub source_file: Option<String>,
    /// One-based source line, when known.
    pub source_line: Option<u32>,
    /// Bytecode offset that was resolved.
    pub bytecode_offset: u64,
}

impl ResolvedWasmSite {
    /// Renders the site as a folded-stack frame label.
    #[must_use]
    pub fn folded_label(&self) -> String {
        let mut label = format!("{}:{}", self.module, self.function_name);
        if let Some(file) = &self.source_file {
            let _ = write!(label, " ({file}");
            if let Some(line) = self.source_line {
                let _ = write!(label, ":{line}");
            }
            label.push(')');
        } else if let Some(line) = self.source_line {
            let _ = write!(label, " (line {line})");
        }
        label
    }
}

/// Resolves a WASM module and bytecode offset to a source site.
///
/// Implementations should return `None` when the module is unknown or the
/// offset does not map to a known function, so callers can keep the raw frame
/// and report it as unresolved.
pub trait WasmFrameResolver {
    /// Resolves `(module_url_or_hash, bytecode_offset)`.
    #[must_use]
    fn resolve(&self, site: (&str, u64)) -> Option<ResolvedWasmSite>;
}

/// Aggregated WASM compilation or instantiation phase statistics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct WasmPhaseStats {
    /// Number of phase events.
    pub events: u64,
    /// Summed duration in microseconds.
    pub total_duration_us: u64,
    /// Longest single event in microseconds.
    pub max_duration_us: u64,
}

/// Summary for one thread or worker lane.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LaneSummary {
    /// Lane name, such as `main` or `Web Worker`.
    pub name: String,
    /// Number of samples attributed to the lane.
    pub samples: u64,
    /// Summed count-column weight.
    pub total_weight: u64,
    /// Distinct folded stacks.
    pub stacks: usize,
}

/// Structured browser profile summary.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BrowserProfileSummary {
    /// Detected input format.
    pub format: BrowserProfileFormat,
    /// Count-column unit across lanes.
    pub weight_kind: SampleWeightKind,
    /// Total samples across lanes.
    pub total_samples: u64,
    /// Total count-column weight across lanes.
    pub total_weight: u64,
    /// Per-lane totals.
    pub lanes: Vec<LaneSummary>,
    /// Samples whose stack contains at least one WASM frame.
    pub wasm_samples: u64,
    /// WASM samples whose WASM frames all resolved.
    pub resolved_wasm_samples: u64,
    /// WASM samples with at least one unresolved WASM frame.
    pub unresolved_wasm_samples: u64,
    /// `unresolved_wasm_samples / total_samples`, in `0.0..=1.0`.
    pub unresolved_wasm_share: f64,
    /// WASM compilation and instantiation phases seen in Chrome traces.
    pub wasm_phases: BTreeMap<String, WasmPhaseStats>,
}

impl BrowserProfileSummary {
    /// Renders a human-readable summary.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(text, "format: {}", self.format.as_str());
        let _ = writeln!(
            text,
            "weight: {} ({})",
            self.weight_kind.as_str(),
            self.weight_kind.unit()
        );
        let _ = writeln!(text, "samples: {}", self.total_samples);
        let _ = writeln!(
            text,
            "total weight: {} {}",
            self.total_weight,
            self.weight_kind.unit()
        );
        for lane in &self.lanes {
            let _ = writeln!(
                text,
                "lane {}: samples={} weight={} stacks={}",
                lane.name, lane.samples, lane.total_weight, lane.stacks
            );
        }
        let _ = writeln!(text, "wasm samples: {}", self.wasm_samples);
        let _ = writeln!(
            text,
            "wasm resolved samples: {}",
            self.resolved_wasm_samples
        );
        let _ = writeln!(
            text,
            "wasm unresolved samples: {} ({:.2}% of samples)",
            self.unresolved_wasm_samples,
            self.unresolved_wasm_share * 100.0
        );
        for (name, stats) in &self.wasm_phases {
            let _ = writeln!(
                text,
                "wasm phase {name}: events={} total_us={} max_us={}",
                stats.events, stats.total_duration_us, stats.max_duration_us
            );
        }
        text
    }
}

/// Folded stacks for one thread or worker lane.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BrowserProfileLane {
    /// Lane name, such as `main` or `Web Worker`.
    pub name: String,
    /// Count-column unit for this lane.
    pub weight_kind: SampleWeightKind,
    /// Number of samples attributed to the lane.
    pub samples: u64,
    /// Summed count-column weight.
    pub total_weight: u64,
    /// Folded stack lines, sorted by stack.
    pub folded: Vec<String>,
}

/// Parsed browser profile with its summary and per-lane folded stacks.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserProfile {
    /// Structured summary.
    pub summary: BrowserProfileSummary,
    /// Per-thread or per-worker folded stacks.
    pub lanes: Vec<BrowserProfileLane>,
}

/// Browser profile parse failure.
#[derive(Debug)]
pub enum BrowserProfileError {
    /// Input is not valid JSON.
    Json(serde_json::Error),
    /// JSON is valid but is not a recognized browser profile.
    UnsupportedFormat,
    /// A recognized format is missing required data.
    Invalid(String),
}

impl std::fmt::Display for BrowserProfileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(error) => write!(formatter, "invalid browser profile JSON: {error}"),
            Self::UnsupportedFormat => write!(
                formatter,
                "unsupported browser profile: expected Chrome .cpuprofile, Chrome Trace JSON, or Firefox Profiler JSON"
            ),
            Self::Invalid(message) => write!(formatter, "invalid browser profile: {message}"),
        }
    }
}

impl std::error::Error for BrowserProfileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::UnsupportedFormat | Self::Invalid(_) => None,
        }
    }
}

impl From<serde_json::Error> for BrowserProfileError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Detects a browser profile format from JSON text.
#[must_use]
pub fn detect_browser_profile_format(input: &str) -> Option<BrowserProfileFormat> {
    let value: Value = serde_json::from_str(input).ok()?;
    detect_value_format(&value)
}

/// Parses a browser profile without resolving WASM frames.
///
/// # Errors
///
/// Returns an error for malformed JSON, unrecognized profile shapes, or a
/// recognized format missing required tables.
pub fn parse_browser_profile(input: &str) -> Result<BrowserProfile, BrowserProfileError> {
    parse_browser_profile_inner(input, None)
}

/// Parses a browser profile and resolves WASM frames through `resolver`.
///
/// # Errors
///
/// Returns an error for malformed JSON, unrecognized profile shapes, or a
/// recognized format missing required tables.
pub fn parse_browser_profile_with_resolver(
    input: &str,
    resolver: &dyn WasmFrameResolver,
) -> Result<BrowserProfile, BrowserProfileError> {
    parse_browser_profile_inner(input, Some(resolver))
}

fn parse_browser_profile_inner(
    input: &str,
    resolver: Option<&dyn WasmFrameResolver>,
) -> Result<BrowserProfile, BrowserProfileError> {
    let value: Value = serde_json::from_str(input)?;
    let format = detect_value_format(&value).ok_or(BrowserProfileError::UnsupportedFormat)?;
    let mut accumulator = Accumulator::new(format);
    match format {
        BrowserProfileFormat::ChromeCpuProfile => {
            parse_chrome_cpuprofile(&value, &mut accumulator, resolver)?;
        }
        BrowserProfileFormat::ChromeTrace => {
            let events = trace_events(&value);
            parse_chrome_trace(events, &mut accumulator, resolver);
        }
        BrowserProfileFormat::FirefoxProfiler => {
            parse_firefox_profiler(&value, &mut accumulator, resolver)?;
        }
    }
    Ok(accumulator.finish())
}

fn detect_value_format(value: &Value) -> Option<BrowserProfileFormat> {
    if value.is_array() {
        return Some(BrowserProfileFormat::ChromeTrace);
    }
    let object = value.as_object()?;
    if object.contains_key("traceEvents") {
        return Some(BrowserProfileFormat::ChromeTrace);
    }
    if object.contains_key("nodes")
        && (object.contains_key("samples")
            || object.contains_key("timeDeltas")
            || object.contains_key("startTime"))
    {
        return Some(BrowserProfileFormat::ChromeCpuProfile);
    }
    if (object.contains_key("meta") || object.contains_key("threads"))
        && (object.contains_key("threads")
            || object.contains_key("frameTable")
            || object.contains_key("samples"))
    {
        return Some(BrowserProfileFormat::FirefoxProfiler);
    }
    None
}

/// Parses a WASM frame such as `wasm://wasm/0123abcd:func[7]+0x10`.
///
/// Hex (`0x10`) and decimal (`16`) bytecode offsets are both accepted.
#[must_use]
pub fn parse_wasm_frame(raw: &str) -> Option<WasmFrame> {
    let rest = raw.strip_prefix("wasm://wasm/")?;
    let (module, mut spec) = match rest.find(':') {
        Some(index) => (&rest[..index], &rest[index + 1..]),
        None => (rest, ""),
    };
    let module = module.trim_end_matches('/');
    if module.is_empty() {
        return None;
    }
    let mut function_index = None;
    for prefix in ["wasm-function[", "func["] {
        if let Some(after) = spec.strip_prefix(prefix)
            && let Some((index, tail)) = after.split_once(']')
        {
            function_index = index.trim().parse().ok();
            spec = tail;
            break;
        }
    }
    let offset_text = spec.rfind('+').map_or(spec, |index| &spec[index + 1..]);
    let bytecode_offset = parse_bytecode_offset(offset_text);
    Some(WasmFrame {
        module: module.to_owned(),
        function_index,
        bytecode_offset,
        raw: raw.to_owned(),
    })
}

fn parse_bytecode_offset(text: &str) -> Option<u64> {
    let text = text.trim().strip_prefix('+').unwrap_or(text.trim());
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

fn wasm_module_id(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("wasm://wasm/")?;
    let end = rest.find([':', '/']).unwrap_or(rest.len());
    let module = &rest[..end];
    (!module.is_empty()).then_some(module)
}

// ---------------------------------------------------------------------------
// Chrome .cpuprofile
// ---------------------------------------------------------------------------

fn parse_chrome_cpuprofile(
    value: &Value,
    accumulator: &mut Accumulator,
    resolver: Option<&dyn WasmFrameResolver>,
) -> Result<(), BrowserProfileError> {
    let nodes = value["nodes"]
        .as_array()
        .ok_or_else(|| BrowserProfileError::Invalid("Chrome .cpuprofile has no nodes".into()))?;
    let mut frames = HashMap::new();
    let mut parents = HashMap::new();
    let mut hit_counts = HashMap::new();
    for node in nodes {
        let Some(id) = node["id"].as_u64() else {
            continue;
        };
        frames.insert(id, cpuprofile_node_frame(&node["callFrame"]));
        hit_counts.insert(id, node["hitCount"].as_u64().unwrap_or(0));
        if let Some(children) = node["children"].as_array() {
            for child in children {
                if let Some(child_id) = child.as_u64() {
                    parents.insert(child_id, id);
                }
            }
        }
    }

    let lane = accumulator.add_lane("main");
    let samples = value["samples"].as_array();
    let time_deltas = value["timeDeltas"].as_array();
    if let Some(samples) = samples {
        let use_time = time_deltas.is_some_and(|deltas| !deltas.is_empty());
        let kind = if use_time {
            SampleWeightKind::TimeMicroseconds
        } else {
            SampleWeightKind::Hits
        };
        for (index, sample) in samples.iter().enumerate() {
            let Some(id) = sample.as_u64() else {
                continue;
            };
            let weight = if use_time {
                time_deltas
                    .and_then(|deltas| deltas.get(index))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            } else {
                1
            };
            let stack = cpuprofile_stack(id, &frames, &parents);
            accumulator.record_sample(lane, &stack, weight, kind, resolver);
        }
    } else {
        for (id, hits) in &hit_counts {
            if *hits == 0 {
                continue;
            }
            let stack = cpuprofile_stack(*id, &frames, &parents);
            accumulator.record_sample(lane, &stack, *hits, SampleWeightKind::Hits, resolver);
        }
    }
    Ok(())
}

fn cpuprofile_node_frame(call_frame: &Value) -> String {
    let url = call_frame["url"].as_str().unwrap_or("");
    let function = call_frame["functionName"]
        .as_str()
        .filter(|name| !name.is_empty())
        .unwrap_or("(anonymous)");
    if url.starts_with("wasm://") {
        let mut raw = format!("{url}:{function}");
        if !raw.contains('+') {
            let offset = call_frame["columnNumber"]
                .as_i64()
                .filter(|offset| *offset > 0)
                .or_else(|| {
                    call_frame["lineNumber"]
                        .as_i64()
                        .filter(|offset| *offset >= 0)
                });
            if let Some(offset) = offset {
                let _ = write!(raw, "+0x{offset:x}");
            }
        }
        return raw;
    }
    if function == "(anonymous)" && !url.is_empty() {
        return url.to_owned();
    }
    function.to_owned()
}

fn cpuprofile_stack(
    id: u64,
    frames: &HashMap<u64, String>,
    parents: &HashMap<u64, u64>,
) -> Vec<String> {
    let mut stack = Vec::new();
    let mut current = Some(id);
    let mut depth = 0;
    while let Some(node) = current {
        if depth >= MAX_STACK_DEPTH {
            break;
        }
        depth += 1;
        if let Some(frame) = frames.get(&node)
            && frame != "(root)"
            && !frame.is_empty()
        {
            stack.push(frame.clone());
        }
        current = parents.get(&node).copied().filter(|parent| *parent != node);
    }
    stack.reverse();
    stack
}

// ---------------------------------------------------------------------------
// Chrome Trace JSON
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct TraceInterval {
    name: String,
    start: f64,
    end: f64,
}

impl TraceInterval {
    fn duration_us(&self) -> u64 {
        micros(self.end - self.start)
    }
}

#[derive(Default)]
struct ThreadEvents {
    intervals: Vec<TraceInterval>,
    open: Vec<(String, f64)>,
}

fn trace_events(value: &Value) -> &[Value] {
    if let Some(events) = value.get("traceEvents").and_then(Value::as_array) {
        return events;
    }
    value.as_array().map_or(&[], Vec::as_slice)
}

fn parse_chrome_trace(
    events: &[Value],
    accumulator: &mut Accumulator,
    resolver: Option<&dyn WasmFrameResolver>,
) {
    let mut thread_names: HashMap<(i64, i64), String> = HashMap::new();
    for event in events {
        if event["ph"].as_str() == Some("M")
            && event["name"].as_str() == Some("thread_name")
            && let (Some(pid), Some(tid), Some(name)) = (
                event["pid"].as_i64(),
                event["tid"].as_i64(),
                event["args"]["name"].as_str(),
            )
        {
            thread_names.insert((pid, tid), name.to_owned());
        }
    }

    let mut threads: BTreeMap<(i64, i64), ThreadEvents> = BTreeMap::new();
    for event in events {
        let Some(phase) = event["ph"].as_str() else {
            continue;
        };
        let (Some(pid), Some(tid)) = (event["pid"].as_i64(), event["tid"].as_i64()) else {
            continue;
        };
        let name = event["name"].as_str().unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let timestamp = event["ts"].as_f64().unwrap_or(0.0);
        let thread = threads.entry((pid, tid)).or_default();
        match phase {
            "X" => {
                let duration = event["dur"].as_f64().unwrap_or(0.0);
                thread.intervals.push(TraceInterval {
                    name: name.to_owned(),
                    start: timestamp,
                    end: timestamp + duration,
                });
            }
            "B" => thread.open.push((name.to_owned(), timestamp)),
            "E" => {
                if let Some((open_name, start)) = thread.open.pop() {
                    thread.intervals.push(TraceInterval {
                        name: open_name,
                        start,
                        end: timestamp,
                    });
                }
            }
            _ => {}
        }
    }

    let single_thread = threads.len() == 1;
    for ((pid, tid), thread) in threads {
        let base_name = thread_names.get(&(pid, tid)).map_or_else(
            || {
                if single_thread {
                    "main".to_owned()
                } else {
                    format!("thread-{tid}")
                }
            },
            |name| normalize_lane_name(name),
        );
        let lane = accumulator.add_lane(&base_name);
        let mut intervals = thread.intervals;
        intervals.sort_by(|left, right| {
            left.start
                .total_cmp(&right.start)
                .then_with(|| right.end.total_cmp(&left.end))
        });
        let mut active: Vec<usize> = Vec::new();
        for index in 0..intervals.len() {
            let interval = &intervals[index];
            active.retain(|active_index| intervals[*active_index].end > interval.start);
            let mut stack = active
                .iter()
                .map(|active_index| intervals[*active_index].name.clone())
                .collect::<Vec<_>>();
            stack.push(interval.name.clone());
            let duration = interval.duration_us();
            if is_wasm_phase(&interval.name) {
                accumulator.record_wasm_phase(&interval.name, duration);
            }
            accumulator.record_sample(
                lane,
                &stack,
                duration,
                SampleWeightKind::TimeMicroseconds,
                resolver,
            );
            active.push(index);
        }
    }
}

fn is_wasm_phase(name: &str) -> bool {
    name.starts_with("v8.wasm.")
        || name.starts_with("WebAssembly.compile")
        || name.starts_with("WebAssembly.instantiate")
        || name.contains("js-to-wasm")
        || name.contains("wasm-to-js")
}

fn normalize_lane_name(raw: &str) -> String {
    let name = raw.trim();
    if name.is_empty() {
        return "main".to_owned();
    }
    let lower = name.to_ascii_lowercase();
    if lower == "main" || lower.ends_with("main") || lower.contains("main thread") {
        "main".to_owned()
    } else {
        name.to_owned()
    }
}

// ---------------------------------------------------------------------------
// Firefox Profiler JSON
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct FirefoxFunc {
    label: String,
    wasm_module: Option<String>,
}

struct FirefoxSampleColumns<'a> {
    stacks: Vec<&'a Value>,
    times: Vec<&'a Value>,
    weights: Vec<&'a Value>,
    weight_type: Option<&'a str>,
}

fn parse_firefox_profiler(
    value: &Value,
    accumulator: &mut Accumulator,
    resolver: Option<&dyn WasmFrameResolver>,
) -> Result<(), BrowserProfileError> {
    let threads = value["threads"]
        .as_array()
        .ok_or_else(|| BrowserProfileError::Invalid("Firefox profile has no threads".into()))?;
    let interval_ms = value["meta"]["interval"].as_f64().unwrap_or(0.0);
    for (thread_index, thread) in threads.iter().enumerate() {
        let base_name = thread["name"]
            .as_str()
            .map_or_else(|| format!("thread-{thread_index}"), normalize_lane_name);
        let lane = accumulator.add_lane(&base_name);

        let string_table = thread
            .get("stringTable")
            .or_else(|| thread.get("stringArray"))
            .and_then(Value::as_array)
            .map(|strings| {
                strings
                    .iter()
                    .map(|string| string.as_str().unwrap_or("").to_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let func_table = &thread["funcTable"];
        let func_schema = &func_table["schema"];
        let func_rows = table_rows(func_table);
        let resource_table = &thread["resourceTable"];
        let resource_schema = &resource_table["schema"];
        let resource_rows = table_rows(resource_table);
        let funcs = func_rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                firefox_func(
                    index,
                    row,
                    func_schema,
                    resource_rows,
                    resource_schema,
                    &string_table,
                )
            })
            .collect::<Vec<_>>();

        let frame_table = &thread["frameTable"];
        let frame_schema = &frame_table["schema"];
        let frame_rows = table_rows(frame_table);
        let stack_table = &thread["stackTable"];
        let stack_schema = &stack_table["schema"];
        let stack_rows = table_rows(stack_table);

        let columns = firefox_sample_columns(thread);
        let mut stack_cache: HashMap<u64, Vec<String>> = HashMap::new();
        for index in 0..columns.stacks.len() {
            let Some(stack_index) = columns.stacks[index].as_u64() else {
                continue;
            };
            let (weight, kind) = firefox_sample_weight(&columns, index, interval_ms);
            let mut frame_label = |frame_index: u64| -> Option<String> {
                firefox_frame_label(frame_index, frame_rows, frame_schema, &funcs)
            };
            let stack = firefox_stack_frames(
                stack_index,
                stack_rows,
                stack_schema,
                &mut frame_label,
                &mut stack_cache,
            );
            if stack.is_empty() {
                continue;
            }
            accumulator.record_sample(lane, &stack, weight, kind, resolver);
        }
    }
    Ok(())
}

fn firefox_func(
    index: usize,
    row: &Value,
    schema: &Value,
    resource_rows: &[Value],
    resource_schema: &Value,
    strings: &[String],
) -> FirefoxFunc {
    let label = string_at(row, schema, "name", Some(0), strings)
        .unwrap_or_else(|| format!("func[{index}]"));
    let file_name = string_at(row, schema, "fileName", None, strings);
    let resource = firefox_resource_name(row, schema, resource_rows, resource_schema, strings);
    let wasm_module = file_name
        .as_deref()
        .and_then(wasm_module_id)
        .or_else(|| resource.as_deref().and_then(wasm_module_id))
        .or_else(|| wasm_module_id(&label))
        .map(str::to_owned);
    FirefoxFunc { label, wasm_module }
}

fn firefox_resource_name(
    row: &Value,
    schema: &Value,
    resource_rows: &[Value],
    resource_schema: &Value,
    strings: &[String],
) -> Option<String> {
    let resource_index = column(row, schema, "resource", None)?.as_u64()?;
    let resource_row = resource_rows.get(usize::try_from(resource_index).ok()?)?;
    if let Some(name) = resource_row.get("name").and_then(Value::as_str) {
        return Some(name.to_owned());
    }
    string_at(resource_row, resource_schema, "name", Some(0), strings)
}

fn firefox_frame_label(
    frame_index: u64,
    frame_rows: &[Value],
    frame_schema: &Value,
    funcs: &[FirefoxFunc],
) -> Option<String> {
    let row = frame_rows.get(usize::try_from(frame_index).ok()?)?;
    let func_index = column(row, frame_schema, "func", Some(0))?.as_u64()?;
    let func = funcs.get(usize::try_from(func_index).ok()?)?;
    if let Some(module) = &func.wasm_module {
        let offset = column(row, frame_schema, "column", Some(2))
            .and_then(Value::as_i64)
            .filter(|offset| *offset > 0)
            .or_else(|| {
                column(row, frame_schema, "line", Some(1))
                    .and_then(Value::as_i64)
                    .filter(|offset| *offset >= 0)
            });
        let mut raw = format!("wasm://wasm/{module}:{}", func.label);
        if let Some(offset) = offset {
            let _ = write!(raw, "+0x{offset:x}");
        }
        Some(raw)
    } else {
        Some(func.label.clone())
    }
}

fn firefox_stack_frames(
    index: u64,
    stack_rows: &[Value],
    stack_schema: &Value,
    frame_label: &mut impl FnMut(u64) -> Option<String>,
    cache: &mut HashMap<u64, Vec<String>>,
) -> Vec<String> {
    if let Some(cached) = cache.get(&index) {
        return cached.clone();
    }
    let mut pending = Vec::new();
    let mut current = Some(index);
    let mut depth = 0;
    while let Some(row_index) = current
        && depth < MAX_STACK_DEPTH
    {
        depth += 1;
        let Some(row) = usize::try_from(row_index)
            .ok()
            .and_then(|idx| stack_rows.get(idx))
        else {
            break;
        };
        if let Some(frame_index) =
            column(row, stack_schema, "frame", Some(1)).and_then(Value::as_u64)
            && let Some(label) = frame_label(frame_index)
        {
            pending.push(label);
        }
        let next = column(row, stack_schema, "prefix", Some(0)).and_then(Value::as_u64);
        if next == Some(row_index) {
            break;
        }
        current = next;
    }
    pending.reverse();
    cache.insert(index, pending.clone());
    pending
}

fn firefox_sample_columns(thread: &Value) -> FirefoxSampleColumns<'_> {
    let samples = &thread["samples"];
    let mut columns = FirefoxSampleColumns {
        stacks: Vec::new(),
        times: Vec::new(),
        weights: Vec::new(),
        weight_type: None,
    };
    if let Some(array) = samples.as_array() {
        columns.stacks.extend(array);
        return columns;
    }
    if let Some(data) = samples["data"].as_array() {
        let schema = &samples["schema"];
        for row in data {
            if let Some(value) = column(row, schema, "stack", Some(0)) {
                columns.stacks.push(value);
            }
            if let Some(value) = column(row, schema, "time", Some(1)) {
                columns.times.push(value);
            }
            if let Some(value) = column(row, schema, "weight", Some(2)) {
                columns.weights.push(value);
            }
        }
    } else {
        if let Some(array) = samples["stack"].as_array() {
            columns.stacks.extend(array);
        }
        if let Some(array) = samples["time"].as_array() {
            columns.times.extend(array);
        }
        if let Some(array) = samples["weight"].as_array() {
            columns.weights.extend(array);
        }
    }
    columns.weight_type = samples["weightType"].as_str();
    columns
}

fn firefox_sample_weight(
    columns: &FirefoxSampleColumns<'_>,
    index: usize,
    interval_ms: f64,
) -> (u64, SampleWeightKind) {
    if let Some(weight) = columns.weights.get(index) {
        let kind = if columns.weight_type == Some("samples") {
            SampleWeightKind::Hits
        } else {
            SampleWeightKind::TimeMicroseconds
        };
        return (json_weight(weight), kind);
    }
    if let Some(time) = columns.times.get(index) {
        let current = time.as_f64().unwrap_or(0.0);
        let previous = index
            .checked_sub(1)
            .and_then(|previous| columns.times.get(previous))
            .and_then(|value| value.as_f64())
            .unwrap_or(current - interval_ms);
        return (
            micros_from_millis((current - previous).max(0.0)),
            SampleWeightKind::TimeMicroseconds,
        );
    }
    (1, SampleWeightKind::Hits)
}

fn json_weight(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_f64().map(micros))
        .unwrap_or(0)
}

fn table_rows(table: &Value) -> &[Value] {
    table["data"].as_array().map_or(&[], Vec::as_slice)
}

fn column<'a>(
    row: &'a Value,
    schema: &Value,
    name: &str,
    fallback: Option<usize>,
) -> Option<&'a Value> {
    if let Some(object) = row.as_object() {
        return object.get(name);
    }
    let array = row.as_array()?;
    let index = schema
        .get(name)
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .or(fallback)?;
    array.get(index)
}

fn string_at(
    row: &Value,
    schema: &Value,
    name: &str,
    fallback: Option<usize>,
    strings: &[String],
) -> Option<String> {
    let index = column(row, schema, name, fallback)?.as_u64()?;
    strings.get(usize::try_from(index).ok()?).cloned()
}

// ---------------------------------------------------------------------------
// Accumulator
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ResolvedFrame {
    label: String,
    wasm: bool,
    resolved: bool,
}

struct LaneBuilder {
    name: String,
    weight_kind: Option<SampleWeightKind>,
    samples: u64,
    total_weight: u64,
    stacks: BTreeMap<String, u64>,
}

struct Accumulator {
    format: BrowserProfileFormat,
    weight_kind: Option<SampleWeightKind>,
    lanes: Vec<LaneBuilder>,
    total_samples: u64,
    total_weight: u64,
    wasm_samples: u64,
    resolved_wasm_samples: u64,
    unresolved_wasm_samples: u64,
    wasm_phases: BTreeMap<String, WasmPhaseStats>,
    frame_cache: HashMap<String, ResolvedFrame>,
}

impl Accumulator {
    fn new(format: BrowserProfileFormat) -> Self {
        Self {
            format,
            weight_kind: None,
            lanes: Vec::new(),
            total_samples: 0,
            total_weight: 0,
            wasm_samples: 0,
            resolved_wasm_samples: 0,
            unresolved_wasm_samples: 0,
            wasm_phases: BTreeMap::new(),
            frame_cache: HashMap::new(),
        }
    }

    fn add_lane(&mut self, base_name: &str) -> usize {
        let base = if base_name.trim().is_empty() {
            "main"
        } else {
            base_name.trim()
        };
        let mut name = base.to_owned();
        let mut suffix = 2;
        while self.lanes.iter().any(|lane| lane.name == name) {
            name = format!("{base}#{suffix}");
            suffix += 1;
        }
        self.lanes.push(LaneBuilder {
            name,
            weight_kind: None,
            samples: 0,
            total_weight: 0,
            stacks: BTreeMap::new(),
        });
        self.lanes.len() - 1
    }

    fn record_wasm_phase(&mut self, name: &str, duration_us: u64) {
        let stats = self.wasm_phases.entry(name.to_owned()).or_default();
        stats.events += 1;
        stats.total_duration_us = stats.total_duration_us.saturating_add(duration_us);
        stats.max_duration_us = stats.max_duration_us.max(duration_us);
    }

    fn record_sample(
        &mut self,
        lane: usize,
        frames: &[String],
        weight: u64,
        kind: SampleWeightKind,
        resolver: Option<&dyn WasmFrameResolver>,
    ) {
        self.weight_kind = Some(SampleWeightKind::merge(self.weight_kind, kind));
        self.total_samples += 1;
        self.total_weight = self.total_weight.saturating_add(weight);

        let mut labels = Vec::with_capacity(frames.len());
        let mut has_wasm = false;
        let mut has_unresolved_wasm = false;
        for frame in frames {
            let resolved_frame = self.resolve_frame(frame, resolver);
            has_wasm |= resolved_frame.wasm;
            has_unresolved_wasm |= resolved_frame.wasm && !resolved_frame.resolved;
            labels.push(resolved_frame.label);
        }
        if has_wasm {
            self.wasm_samples += 1;
            if has_unresolved_wasm {
                self.unresolved_wasm_samples += 1;
            } else {
                self.resolved_wasm_samples += 1;
            }
        }

        let key = folded_key(&labels);
        let lane = &mut self.lanes[lane];
        lane.weight_kind = Some(SampleWeightKind::merge(lane.weight_kind, kind));
        lane.samples += 1;
        lane.total_weight = lane.total_weight.saturating_add(weight);
        *lane.stacks.entry(key).or_insert(0) += weight;
    }

    fn resolve_frame(
        &mut self,
        frame: &str,
        resolver: Option<&dyn WasmFrameResolver>,
    ) -> ResolvedFrame {
        if let Some(cached) = self.frame_cache.get(frame) {
            return cached.clone();
        }
        let resolved_frame = if let Some(wasm) = parse_wasm_frame(frame) {
            let site = match (wasm.bytecode_offset, resolver) {
                (Some(offset), Some(resolver)) => resolver.resolve((&wasm.module, offset)),
                _ => None,
            };
            match site {
                Some(site) => ResolvedFrame {
                    label: site.folded_label(),
                    wasm: true,
                    resolved: true,
                },
                None => ResolvedFrame {
                    label: wasm.raw,
                    wasm: true,
                    resolved: false,
                },
            }
        } else {
            ResolvedFrame {
                label: frame.to_owned(),
                wasm: false,
                resolved: false,
            }
        };
        self.frame_cache
            .insert(frame.to_owned(), resolved_frame.clone());
        resolved_frame
    }

    fn finish(self) -> BrowserProfile {
        let weight_kind = self.weight_kind.unwrap_or(SampleWeightKind::Hits);
        let mut lanes = Vec::with_capacity(self.lanes.len());
        let mut lane_summaries = Vec::with_capacity(self.lanes.len());
        for lane in self.lanes {
            let folded = lane
                .stacks
                .iter()
                .map(|(stack, weight)| format!("{stack} {weight}"))
                .collect::<Vec<_>>();
            lane_summaries.push(LaneSummary {
                name: lane.name.clone(),
                samples: lane.samples,
                total_weight: lane.total_weight,
                stacks: folded.len(),
            });
            lanes.push(BrowserProfileLane {
                name: lane.name,
                weight_kind: lane.weight_kind.unwrap_or(SampleWeightKind::Hits),
                samples: lane.samples,
                total_weight: lane.total_weight,
                folded,
            });
        }
        BrowserProfile {
            summary: BrowserProfileSummary {
                format: self.format,
                weight_kind,
                total_samples: self.total_samples,
                total_weight: self.total_weight,
                lanes: lane_summaries,
                wasm_samples: self.wasm_samples,
                resolved_wasm_samples: self.resolved_wasm_samples,
                unresolved_wasm_samples: self.unresolved_wasm_samples,
                unresolved_wasm_share: share(self.unresolved_wasm_samples, self.total_samples),
                wasm_phases: self.wasm_phases,
            },
            lanes,
        }
    }
}

fn folded_key(frames: &[String]) -> String {
    frames
        .iter()
        .map(|frame| escape_frame(frame))
        .collect::<Vec<_>>()
        .join(";")
}

fn share(part: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { ratio(part, total) }
}

#[allow(clippy::cast_precision_loss)] // Shares are approximate by nature.
fn ratio(part: u64, total: u64) -> f64 {
    part as f64 / total as f64
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn micros(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        value.round() as u64
    } else {
        0
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn micros_from_millis(value: f64) -> u64 {
    if value.is_finite() && value > 0.0 {
        (value * 1000.0).round() as u64
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Artifacts
// ---------------------------------------------------------------------------

/// Paths written by [`write_browser_profile_artifacts`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrowserProfileArtifacts {
    /// `summary.json`.
    pub summary_json: PathBuf,
    /// `summary.txt`.
    pub summary_txt: PathBuf,
    /// Merged `stacks.folded`.
    pub stacks_folded: PathBuf,
    /// Per-lane folded files keyed by lane name.
    pub lane_folded: BTreeMap<String, PathBuf>,
}

/// Writes standard Hot Lap browser-profile artifacts.
///
/// Produces `summary.json`, `summary.txt`, a merged `stacks.folded`, and one
/// `stacks.<lane>.folded` file per lane.
///
/// # Errors
///
/// Returns an error when the directory cannot be created or a file cannot be
/// written.
pub fn write_browser_profile_artifacts(
    out_dir: &Path,
    summary: &BrowserProfileSummary,
    stacks: &[BrowserProfileLane],
) -> std::io::Result<BrowserProfileArtifacts> {
    std::fs::create_dir_all(out_dir)?;
    let summary_json = out_dir.join("summary.json");
    let summary_txt = out_dir.join("summary.txt");
    let stacks_folded = out_dir.join("stacks.folded");

    let json = serde_json::to_string_pretty(summary).map_err(std::io::Error::other)?;
    std::fs::write(&summary_json, format!("{json}\n"))?;
    std::fs::write(&summary_txt, summary.text())?;

    let mut merged: BTreeMap<&str, u64> = BTreeMap::new();
    for lane in stacks {
        for line in &lane.folded {
            if let Some((stack, weight)) = split_folded_line(line) {
                *merged.entry(stack).or_insert(0) += weight;
            }
        }
    }
    let mut merged_text = String::new();
    for (stack, weight) in &merged {
        let _ = writeln!(merged_text, "{stack} {weight}");
    }
    std::fs::write(&stacks_folded, merged_text)?;

    let mut lane_folded = BTreeMap::new();
    let mut used_stems = Vec::new();
    for lane in stacks {
        let stem = unique_lane_stem(&lane.name, &mut used_stems);
        let path = out_dir.join(format!("stacks.{stem}.folded"));
        let mut text = String::new();
        for line in &lane.folded {
            let _ = writeln!(text, "{line}");
        }
        std::fs::write(&path, text)?;
        lane_folded.insert(lane.name.clone(), path);
    }

    Ok(BrowserProfileArtifacts {
        summary_json,
        summary_txt,
        stacks_folded,
        lane_folded,
    })
}

fn split_folded_line(line: &str) -> Option<(&str, u64)> {
    let (stack, weight) = line.rsplit_once(' ')?;
    Some((stack, weight.parse().ok()?))
}

fn unique_lane_stem(name: &str, used: &mut Vec<String>) -> String {
    let base = lane_stem(name);
    let mut stem = base.clone();
    let mut suffix = 2;
    while used.contains(&stem) {
        stem = format!("{base}_{suffix}");
        suffix += 1;
    }
    used.push(stem.clone());
    stem
}

fn lane_stem(name: &str) -> String {
    let mut stem = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            stem.push(character.to_ascii_lowercase());
        } else if !stem.ends_with('_') {
            stem.push('_');
        }
    }
    let stem = stem.trim_matches('_').to_owned();
    if stem.is_empty() {
        "lane".to_owned()
    } else {
        stem
    }
}
