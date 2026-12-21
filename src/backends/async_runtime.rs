use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backends::{BackendResult, ProfileRequest, ProfileResult};
use crate::cli::AsyncBackendChoice;

pub const ASYNC_TASKS_SCOPE: &str = "tasks";
pub const ASYNC_TASKS_SCOPE_NOTE: &str = "measures runtime task polls, durations, wakes, and resources from an instrumented runtime source; do not sum with OS worker-thread waits";
pub const TOKIO_CONSOLE_BIND_ENV: &str = "TOKIO_CONSOLE_BIND";
pub const TOKIO_CONSOLE_DEFAULT_ADDR: &str = "http://127.0.0.1:6669";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncRuntimeKind {
    Tokio,
}

impl AsyncRuntimeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tokio => "tokio",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AsyncEndpoint {
    Tcp(String),
    UnixSocket(PathBuf),
}

impl AsyncEndpoint {
    /// Parses a `tokio-console` / `TOKIO_CONSOLE_BIND` endpoint URI or address.
    ///
    /// Accepts `http://host:port`, `host:port`, or `file://localhost/path/to.sock` /
    /// `file:///path/to.sock` / absolute Unix path. `https://` is rejected because
    /// Hot Lap builds `tonic` without TLS support.
    ///
    /// # Errors
    ///
    /// Returns a descriptive error for empty, relative-file, or unsupported schemes.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("async endpoint address must not be empty".to_owned());
        }
        if let Some(rest) = trimmed.strip_prefix("file://") {
            let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
            if path_part.is_empty() || !path_part.starts_with('/') {
                return Err(format!(
                    "Unix socket endpoint '{trimmed}' must specify an absolute path"
                ));
            }
            return Ok(Self::UnixSocket(PathBuf::from(path_part)));
        }
        if trimmed.starts_with('/') {
            return Ok(Self::UnixSocket(PathBuf::from(trimmed)));
        }
        if trimmed.starts_with("https://") {
            return Err(format!(
                "unsupported TLS endpoint '{trimmed}'; Hot Lap's tokio-console client does not enable TLS (use http:// or file://localhost/...)"
            ));
        }
        if trimmed.starts_with("http://") {
            return Ok(Self::Tcp(trimmed.to_owned()));
        }
        if trimmed.contains("://") {
            return Err(format!(
                "unsupported async endpoint scheme in '{trimmed}'; expected http://, host:port, or file://localhost/..."
            ));
        }
        Ok(Self::Tcp(format!("http://{trimmed}")))
    }

    #[must_use]
    pub fn uri(&self) -> String {
        match self {
            Self::Tcp(url) => url.clone(),
            Self::UnixSocket(path) => format!("file://localhost{}", path.display()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AsyncProbeResult {
    Available {
        runtime: AsyncRuntimeKind,
        endpoint: Option<AsyncEndpoint>,
        reason: String,
    },
    Unavailable {
        reason: String,
        remediation: String,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncTaskState {
    Running,
    Idle,
    Scheduled,
    Completed,
    #[default]
    Unknown,
}

impl AsyncTaskState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Scheduled => "scheduled",
            Self::Completed => "completed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsyncTaskEntry {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spawn_location: Option<String>,
    pub state: AsyncTaskState,
    pub polls: u64,
    pub busy_ns: u64,
    pub scheduled_ns: u64,
    pub idle_ns: u64,
    pub total_ns: u64,
    pub wakes: u64,
    pub self_wakes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_poll_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreliable_scheduled_reason: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl AsyncTaskEntry {
    /// Returns `true` when the collector flagged `scheduled_ns` as unreliable
    /// (for example, Tokio's `block_on` root future with no `tokio::task::waker`
    /// events, where `console-subscriber` charges inter-poll idle time into
    /// `scheduled_ns`).
    #[must_use]
    pub fn has_unreliable_scheduled_time(&self) -> bool {
        self.unreliable_scheduled_reason.is_some()
            || (self.wakes == 0 && self.fields.get("kind").map(String::as_str) == Some("block_on"))
    }

    #[must_use]
    pub fn ranking_ns(&self) -> u64 {
        if self.has_unreliable_scheduled_time() {
            self.busy_ns
        } else {
            self.busy_ns.saturating_add(self.scheduled_ns)
        }
    }

    #[must_use]
    pub fn display_label(&self) -> String {
        if let Some(name) = &self.name
            && !name.is_empty()
        {
            return name.clone();
        }
        if let Some(location) = &self.spawn_location
            && !location.is_empty()
        {
            return location.clone();
        }
        format!("task {}", self.id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsyncResourceSummary {
    pub id: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concrete_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub total_ops: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_ns: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsyncWarning {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AsyncTaskSummary {
    pub runtime: AsyncRuntimeKind,
    pub source: String,
    pub scope: String,
    pub unit: String,
    pub scope_note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_window_ms: Option<u64>,
    pub updates_received: u64,
    pub dropped_events: u64,
    pub total_tasks_observed: usize,
    pub active_tasks: usize,
    pub completed_tasks: usize,
    pub tasks: Vec<AsyncTaskEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<AsyncResourceSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<AsyncWarning>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Scheduled-time aggregates that keep unreliable `block_on` root time separate
/// from executor queue delay. Raw per-task `scheduled_ns` counters are untouched.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ScheduledAggregates {
    /// Sum of `scheduled_ns` over tasks with reliable scheduled time, or `None`
    /// when no task is eligible or the sum overflows `u64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reliable_scheduled_ns: Option<u64>,
    /// Number of tasks whose `scheduled_ns` is flagged unreliable.
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub unreliable_scheduled_tasks: usize,
    /// Sum of `scheduled_ns` over the excluded unreliable tasks, or `None` when
    /// nothing was excluded or the sum overflows `u64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreliable_scheduled_ns: Option<u64>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

impl AsyncTaskSummary {
    /// Sorts tasks deterministically, refreshes aggregate counts, and computes lint warnings.
    pub fn finalize(&mut self) {
        self.tasks.sort_by(|left, right| {
            let left_active = left.ranking_ns();
            let right_active = right.ranking_ns();
            right_active
                .cmp(&left_active)
                .then_with(|| right.polls.cmp(&left.polls))
                .then_with(|| left.id.cmp(&right.id))
        });
        self.resources.sort_by(|left, right| {
            right
                .total_ops
                .cmp(&left.total_ops)
                .then_with(|| left.id.cmp(&right.id))
        });
        self.total_tasks_observed = self.tasks.len();
        self.completed_tasks = self
            .tasks
            .iter()
            .filter(|task| task.state == AsyncTaskState::Completed)
            .count();
        self.active_tasks = self
            .total_tasks_observed
            .saturating_sub(self.completed_tasks);
        self.warnings.clear();
        for task in &self.tasks {
            if task.wakes > 0 && task.self_wakes.saturating_mul(2) >= task.wakes {
                self.warnings.push(AsyncWarning {
                    code: "self_wakes".to_owned(),
                    task_id: Some(task.id),
                    message: format!(
                        "task {} ({}) woke itself {}/{} times",
                        task.id,
                        task.display_label(),
                        task.self_wakes,
                        task.wakes
                    ),
                });
            }
            if task.state == AsyncTaskState::Completed && task.polls == 1 && task.wakes == 0 {
                self.warnings.push(AsyncWarning {
                    code: "never_yielded".to_owned(),
                    task_id: Some(task.id),
                    message: format!(
                        "task {} ({}) completed after 1 poll without yielding",
                        task.id,
                        task.display_label()
                    ),
                });
            }
        }
        let block_on_note = "Tokio block_on root task(s) emit no tokio::task::waker events (ParkThread waker), so console-subscriber charges inter-poll idle time to scheduled_ns; ranking uses busy_ns for those tasks";
        if self
            .tasks
            .iter()
            .any(AsyncTaskEntry::has_unreliable_scheduled_time)
            && !self.diagnostics.iter().any(|d| d == block_on_note)
        {
            self.diagnostics.push(block_on_note.to_owned());
        }
        for key in [
            "reliable_scheduled_ns",
            "unreliable_scheduled_tasks",
            "unreliable_scheduled_ns",
        ] {
            self.extra.remove(key);
        }
        if let Ok(serde_json::Value::Object(aggregates)) =
            serde_json::to_value(self.scheduled_aggregates())
        {
            self.extra.extend(aggregates);
        }
    }

    /// Separates reliable executor `scheduled_ns` from unreliable `block_on`
    /// root time, using checked addition so huge counters never wrap.
    #[must_use]
    pub fn scheduled_aggregates(&self) -> ScheduledAggregates {
        let mut reliable_sum = Some(0_u64);
        let mut reliable_tasks = 0_usize;
        let mut unreliable_sum = Some(0_u64);
        let mut unreliable_tasks = 0_usize;
        for task in &self.tasks {
            if task.has_unreliable_scheduled_time() {
                unreliable_tasks = unreliable_tasks.saturating_add(1);
                unreliable_sum = unreliable_sum.and_then(|sum| sum.checked_add(task.scheduled_ns));
            } else {
                reliable_tasks = reliable_tasks.saturating_add(1);
                reliable_sum = reliable_sum.and_then(|sum| sum.checked_add(task.scheduled_ns));
            }
        }
        ScheduledAggregates {
            reliable_scheduled_ns: reliable_sum.filter(|_| reliable_tasks > 0),
            unreliable_scheduled_tasks: unreliable_tasks,
            unreliable_scheduled_ns: unreliable_sum.filter(|_| unreliable_tasks > 0),
        }
    }

    #[must_use]
    pub fn folded_busy_stacks(&self) -> String {
        self.render_folded_metric(|task| (task.busy_ns > 0).then_some(task.busy_ns))
    }

    #[must_use]
    pub fn folded_scheduled_stacks(&self) -> String {
        // Exclude tasks whose scheduled_ns is flagged unreliable (e.g. Tokio block_on)
        // so the scheduled lane never conflates idle wait time with executor queue delay.
        self.render_folded_metric(|task| {
            (!task.has_unreliable_scheduled_time() && task.scheduled_ns > 0)
                .then_some(task.scheduled_ns)
        })
    }

    fn render_folded_metric(&self, weight: impl Fn(&AsyncTaskEntry) -> Option<u64>) -> String {
        let mut lines = Vec::new();
        let runtime = self.runtime.as_str();
        for task in &self.tasks {
            let Some(value) = weight(task) else {
                continue;
            };
            let label = task.display_label();
            let mut frames = vec![runtime, task.state.as_str()];
            if let Some(location) = task.spawn_location.as_deref()
                && !location.is_empty()
                && location != label
            {
                frames.push(location);
            }
            frames.push(label.as_str());
            let stack = frames
                .into_iter()
                .map(crate::folded::task_frame)
                .collect::<Vec<_>>()
                .join(";");
            lines.push(format!("{stack} {value}"));
        }
        if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        }
    }

    #[must_use]
    pub fn text(&self) -> String {
        use crate::folded::printable_field;
        let mut out = String::new();
        let _ = writeln!(out, "runtime: {}", self.runtime.as_str());
        let _ = writeln!(out, "source: {}", self.source);
        let _ = writeln!(out, "scope: {} ({})", self.scope, self.scope_note);
        let _ = writeln!(out, "unit: {}", self.unit);
        if let Some(endpoint) = &self.endpoint {
            let _ = writeln!(out, "endpoint: {}", printable_field(endpoint));
        }
        if let Some(window_ms) = self.capture_window_ms {
            let _ = writeln!(out, "capture window (ms): {window_ms}");
        }
        let _ = writeln!(
            out,
            "updates received: {} (dropped events: {})",
            self.updates_received, self.dropped_events
        );
        let _ = writeln!(
            out,
            "tasks observed: {} (active: {}, completed: {})",
            self.total_tasks_observed, self.active_tasks, self.completed_tasks
        );
        self.write_scheduled_aggregate_line(&mut out);
        if !self.tasks.is_empty() {
            out.push_str("\nTop tasks by busy + scheduled duration\n");
            for task in self.tasks.iter().take(25) {
                let sched_suffix = if task.has_unreliable_scheduled_time() {
                    " (includes idle; no task waker)"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "task {:>6} [{}] polls={:>6} busy={}ns sched={}ns{} idle={}ns wakes={}/{}self  {}",
                    task.id,
                    task.state.as_str(),
                    task.polls,
                    task.busy_ns,
                    task.scheduled_ns,
                    sched_suffix,
                    task.idle_ns,
                    task.wakes,
                    task.self_wakes,
                    printable_field(&task.display_label()),
                );
                if let Some(location) = &task.spawn_location
                    && task.display_label() != *location
                {
                    let _ = writeln!(out, "    at {}", printable_field(location));
                }
            }
        }
        if !self.resources.is_empty() {
            out.push_str("\nTop resources by observed poll ops\n");
            for resource in self.resources.iter().take(15) {
                let label = resource
                    .concrete_type
                    .as_deref()
                    .or(resource.location.as_deref())
                    .unwrap_or("unknown");
                let _ = writeln!(
                    out,
                    "resource {:>6} [{}] ops={:>6}  {}",
                    resource.id,
                    printable_field(&resource.kind),
                    resource.total_ops,
                    printable_field(label)
                );
            }
        }
        if !self.warnings.is_empty() {
            out.push_str("\nWarnings\n");
            for warning in &self.warnings {
                let _ = writeln!(
                    out,
                    "- [{}] {}",
                    warning.code,
                    printable_field(&warning.message)
                );
            }
        }
        if !self.diagnostics.is_empty() {
            out.push_str("\nDiagnostics\n");
            for diagnostic in &self.diagnostics {
                let _ = writeln!(out, "- {}", printable_field(diagnostic));
            }
        }
        out
    }

    fn write_scheduled_aggregate_line(&self, out: &mut String) {
        let aggregates = self.scheduled_aggregates();
        if aggregates.unreliable_scheduled_tasks == 0 {
            return;
        }
        let excluded = aggregates
            .unreliable_scheduled_ns
            .map_or_else(|| "overflow".to_owned(), |ns| format!("{ns}ns"));
        let reliable = aggregates
            .reliable_scheduled_ns
            .map_or_else(|| "unavailable".to_owned(), |ns| format!("{ns}ns"));
        let _ = writeln!(
            out,
            "scheduled aggregate: {} task(s) excluded as unreliable ({excluded}); reliable scheduled total: {reliable}",
            aggregates.unreliable_scheduled_tasks
        );
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AsyncCargoProbe {
    pub ready: bool,
    pub detected: bool,
    pub remediation: Option<String>,
}

pub trait AsyncCollector: Sync {
    fn backend_choice(&self) -> AsyncBackendChoice;

    fn runtime(&self) -> AsyncRuntimeKind;

    fn probe(&self, request: &ProfileRequest) -> AsyncProbeResult;

    fn probe_cargo(&self, _query: &CargoPrereqQuery<'_>) -> Option<AsyncCargoProbe> {
        None
    }

    /// Collects task-level async profiling artifacts.
    ///
    /// # Errors
    ///
    /// Returns an error if setup, connection, target execution, or artifact
    /// serialization fails.
    fn collect(&self, request: &ProfileRequest) -> BackendResult<ProfileResult>;

    /// Attach only to the process launched by the OS recorder.
    ///
    /// # Errors
    /// Returns an error if ownership cannot be established or the peer stops.
    fn collect_dual(
        &self,
        request: &ProfileRequest,
        pid_path: &Path,
        os_done: &std::sync::atomic::AtomicBool,
    ) -> BackendResult<ProfileResult>;
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TokioPrereqReport {
    pub has_tokio: bool,
    pub has_console_subscriber: bool,
    pub tokio_unstable_enabled: bool,
}

impl TokioPrereqReport {
    #[must_use]
    pub fn ready_for_auto(&self) -> bool {
        self.has_tokio && self.has_console_subscriber && self.tokio_unstable_enabled
    }

    #[must_use]
    pub fn remediation(&self) -> Option<String> {
        let mut missing = Vec::new();
        if !self.has_tokio {
            missing.push("dependency `tokio` (with `features = [\"tracing\"]`)");
        }
        if !self.has_console_subscriber {
            missing
                .push("dependency `console-subscriber` (and calling `console_subscriber::init()`)");
        }
        if !self.tokio_unstable_enabled {
            missing.push("`RUSTFLAGS=\"--cfg tokio_unstable\"`");
        }
        if missing.is_empty() {
            None
        } else {
            Some(format!("missing {}", missing.join(" and ")))
        }
    }
}

#[must_use]
pub fn env_enables_tokio_unstable(
    rustflags: Option<&str>,
    encoded_rustflags: Option<&str>,
) -> bool {
    let contains_flag = |flags: &str, sep: char| {
        let parts: Vec<&str> = flags.split(sep).filter(|s| !s.is_empty()).collect();
        parts
            .windows(2)
            .any(|w| w[0] == "--cfg" && w[1] == "tokio_unstable")
            || parts.contains(&"--cfg=tokio_unstable")
    };
    // Match Cargo precedence: CARGO_ENCODED_RUSTFLAGS overrides RUSTFLAGS entirely.
    if let Some(encoded) = encoded_rustflags {
        return contains_flag(encoded, '\x1f');
    }
    rustflags.is_some_and(|flags| contains_flag(flags, ' '))
}

/// Walks `crate_root` and its ancestors for `.cargo/config.toml` / `.cargo/config`,
/// ignoring comments and checking only `[build] rustflags` (and `[target.<triple>]`
/// when `target` is given).
#[must_use]
pub fn config_enables_tokio_unstable(crate_root: &Path) -> bool {
    config_enables_tokio_unstable_for_target(crate_root, None)
}

#[must_use]
pub fn config_enables_tokio_unstable_for_target(crate_root: &Path, target: Option<&str>) -> bool {
    let active = collect_cargo_config_rustflags(crate_root, target);
    tokens_enable_tokio_unstable(&active)
}

/// Collects the active `rustflags` tokens from Cargo config files for `crate_root`
/// and `target`, following Cargo's search order (`$CARGO_HOME` / `$HOME/.cargo`
/// plus `crate_root` ancestors), legacy `config`-before-`config.toml` precedence,
/// `[build].target` / host-triple resolution, `cfg(...)` target matching, and
/// array merging across config layers.
pub(crate) fn collect_cargo_config_rustflags(
    crate_root: &Path,
    target: Option<&str>,
) -> Vec<String> {
    let (target_flags, build_flags) = collect_cargo_config_rustflags_layers(crate_root, target);
    // Match Cargo precedence: matching [target.*].rustflags overrides [build].rustflags.
    target_flags.or(build_flags).unwrap_or_default()
}

pub(crate) fn collect_cargo_config_rustflags_layers(
    crate_root: &Path,
    target: Option<&str>,
) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let resolved_target = target
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| config_build_target(crate_root))
        .or_else(host_target_triple);
    let target_cfg_atoms = resolved_target.as_deref().and_then(rustc_target_cfg_atoms);

    let mut target_flags: Option<Vec<String>> = None;
    let mut build_flags: Option<Vec<String>> = None;
    for dir in cargo_config_dirs(crate_root) {
        let Some(contents) = read_cargo_config_in_dir(&dir) else {
            continue;
        };
        let (file_target, file_build) = extract_cargo_config_rustflags(
            &contents,
            resolved_target.as_deref(),
            target_cfg_atoms.as_ref(),
        );
        for (slot, next) in [
            (&mut target_flags, file_target),
            (&mut build_flags, file_build),
        ] {
            if let Some((is_array, tokens)) = next {
                if is_array {
                    slot.get_or_insert_with(Vec::new).extend(tokens);
                } else {
                    *slot = Some(tokens);
                }
            }
        }
    }
    (target_flags, build_flags)
}

fn cargo_config_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CARGO_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".cargo"))
}

fn same_config_dir(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Returns Cargo config directories ordered furthest-to-closest (lowest to
/// highest precedence): `$CARGO_HOME` (or `$HOME/.cargo`), then ancestor
/// `.cargo` directories ending at `crate_root/.cargo`.
fn cargo_config_dirs(crate_root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let cargo_home = cargo_config_home();
    if let Some(home) = &cargo_home {
        dirs.push(home.clone());
    }
    let mut ancestors: Vec<&Path> = crate_root.ancestors().collect();
    ancestors.reverse();
    for dir in ancestors {
        let dot_cargo = dir.join(".cargo");
        if cargo_home
            .as_ref()
            .is_some_and(|home| same_config_dir(home, &dot_cargo))
        {
            continue;
        }
        dirs.push(dot_cargo);
    }
    dirs
}

/// Reads Cargo config from a single config directory, honoring Cargo's legacy
/// `config` precedence over `config.toml`.
fn read_cargo_config_in_dir(dir: &Path) -> Option<String> {
    [dir.join("config"), dir.join("config.toml")]
        .into_iter()
        .find_map(|candidate| std::fs::read_to_string(candidate).ok())
}

fn config_build_target(crate_root: &Path) -> Option<String> {
    for dir in cargo_config_dirs(crate_root).into_iter().rev() {
        let Some(contents) = read_cargo_config_in_dir(&dir) else {
            continue;
        };
        let mut section = String::new();
        let mut in_target_array = false;
        let mut target_array_buf = String::new();
        let parse_single_target = |raw: &str| -> Option<String> {
            let inner = raw
                .trim()
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))?;
            let items: Vec<&str> = inner
                .split(',')
                .map(|s| s.trim().trim_matches(['"', '\'']))
                .filter(|s| !s.is_empty())
                .collect();
            (items.len() == 1).then(|| items[0].to_owned())
        };
        for raw_line in contents.lines() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if !in_target_array && line.starts_with('[') && line.ends_with(']') {
                line.clone_into(&mut section);
                continue;
            }
            if in_target_array {
                target_array_buf.push(' ');
                target_array_buf.push_str(line);
                if contains_closing_bracket(line) {
                    in_target_array = false;
                    if let Some(target) = parse_single_target(&target_array_buf) {
                        return Some(target);
                    }
                    target_array_buf.clear();
                }
                continue;
            }
            if section == "[build]"
                && let Some((key, value)) = line.split_once('=')
                && key.trim() == "target"
            {
                let trimmed = value.trim();
                if trimmed.starts_with('[') {
                    if contains_closing_bracket(trimmed) {
                        if let Some(target) = parse_single_target(trimmed) {
                            return Some(target);
                        }
                    } else {
                        in_target_array = true;
                        trimmed.clone_into(&mut target_array_buf);
                    }
                } else {
                    let scalar = trimmed.trim_matches(['"', '\'']);
                    if !scalar.is_empty() {
                        return Some(scalar.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn rustc_target_cfg_atoms(target: &str) -> Option<std::collections::BTreeSet<String>> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = std::process::Command::new(rustc)
        .args(["--print", "cfg", "--target", target])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    Some(
        stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    )
}

fn section_matches_target_cfg(
    section: &str,
    cfg_atoms: Option<&std::collections::BTreeSet<String>>,
) -> bool {
    let Some(atoms) = cfg_atoms else {
        return false;
    };
    let Some(rest) = section
        .strip_prefix("[target.'cfg(")
        .and_then(|s| s.strip_suffix(")']"))
        .or_else(|| {
            section
                .strip_prefix("[target.\"cfg(")
                .and_then(|s| s.strip_suffix(")\"]"))
        })
    else {
        return false;
    };
    eval_cfg_expr(rest.trim(), atoms)
}

fn eval_cfg_expr(expr: &str, atoms: &std::collections::BTreeSet<String>) -> bool {
    let expr = expr.trim();
    if let Some(inner) = expr.strip_prefix("not(").and_then(|s| s.strip_suffix(')')) {
        return !eval_cfg_expr(inner, atoms);
    }
    if let Some(inner) = expr.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_cfg(inner)
            .into_iter()
            .all(|part| eval_cfg_expr(part, atoms));
    }
    if let Some(inner) = expr.strip_prefix("any(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_cfg(inner)
            .into_iter()
            .any(|part| eval_cfg_expr(part, atoms));
    }
    if let Some((key, val)) = expr.split_once('=') {
        let normalized = format!("{}={}", key.trim(), val.trim());
        return atoms.contains(&normalized);
    }
    atoms.contains(expr)
}

fn split_top_level_cfg(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(input[start..idx].trim());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

type ParsedRustflags = (bool, Vec<String>);

fn extract_cargo_config_rustflags(
    contents: &str,
    target: Option<&str>,
    cfg_atoms: Option<&std::collections::BTreeSet<String>>,
) -> (Option<ParsedRustflags>, Option<ParsedRustflags>) {
    let mut target_rustflags: Option<ParsedRustflags> = None;
    let mut build_rustflags: Option<ParsedRustflags> = None;
    let mut section = String::new();
    let mut in_rustflags_array = false;
    let mut array_section = String::new();
    let mut array_buf = String::new();
    let matches_target = |sec: &str| {
        let triple = sec
            .strip_prefix("[target.")
            .and_then(|s| s.strip_suffix(']'))
            .map(|s| {
                s.strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                    .unwrap_or(s)
            });
        target.is_some() && triple == target || section_matches_target_cfg(sec, cfg_atoms)
    };
    let record = |sec: &str,
                  val: &str,
                  target_out: &mut Option<ParsedRustflags>,
                  build_out: &mut Option<ParsedRustflags>| {
        let parsed = parse_rustflags_value(val);
        if matches_target(sec) {
            if let Some((is_array, existing)) = target_out.as_mut() {
                // Distinct matching [target.*] sections within one file join in order.
                *is_array = *is_array && parsed.0;
                existing.extend(parsed.1);
            } else {
                *target_out = Some(parsed);
            }
        } else if sec == "[build]" {
            *build_out = Some(parsed);
        }
    };
    for raw_line in contents.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if !in_rustflags_array && line.starts_with('[') && line.ends_with(']') {
            line.clone_into(&mut section);
            continue;
        }
        let section_matches = section == "[build]" || matches_target(&section);
        if !section_matches {
            continue;
        }
        if in_rustflags_array {
            array_buf.push(' ');
            array_buf.push_str(line);
            if contains_closing_bracket(line) {
                in_rustflags_array = false;
                record(
                    &array_section,
                    &array_buf,
                    &mut target_rustflags,
                    &mut build_rustflags,
                );
                array_buf.clear();
            }
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "rustflags"
        {
            let value = value.trim();
            if value.starts_with('[') && !contains_closing_bracket(value) {
                in_rustflags_array = true;
                section.clone_into(&mut array_section);
                value.clone_into(&mut array_buf);
            } else {
                record(&section, value, &mut target_rustflags, &mut build_rustflags);
            }
        }
    }
    (target_rustflags, build_rustflags)
}

fn parse_rustflags_value(raw: &str) -> ParsedRustflags {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        return (true, parse_toml_string_array(inner));
    }
    let decoded = if let Some(inner) = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        decode_toml_basic_string(inner)
    } else if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        inner.to_owned()
    } else {
        trimmed.to_owned()
    };
    let tokens = decoded
        .split_ascii_whitespace()
        .map(ToOwned::to_owned)
        .collect();
    (false, tokens)
}

fn decode_toml_basic_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            push_toml_escape(&mut out, &mut chars);
        } else {
            out.push(ch);
        }
    }
    out
}

fn push_toml_escape(out: &mut String, chars: &mut std::str::Chars<'_>) {
    let Some(esc) = chars.next() else {
        out.push('\\');
        return;
    };
    match esc {
        'b' => out.push('\u{0008}'),
        't' => out.push('\t'),
        'n' => out.push('\n'),
        'f' => out.push('\u{000C}'),
        'r' => out.push('\r'),
        '"' => out.push('"'),
        '\\' => out.push('\\'),
        'u' => push_toml_unicode_escape(out, chars, 4),
        'U' => push_toml_unicode_escape(out, chars, 8),
        other => {
            out.push('\\');
            out.push(other);
        }
    }
}

fn push_toml_unicode_escape(out: &mut String, chars: &mut std::str::Chars<'_>, digits: usize) {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        if let Some(ch) = chars.next() {
            hex.push(ch);
        }
    }
    if hex.len() == digits
        && let Ok(code) = u32::from_str_radix(&hex, 16)
        && let Some(ch) = char::from_u32(code)
    {
        out.push(ch);
    }
}

fn parse_toml_string_array(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let mut value = String::new();
            while let Some(next) = chars.next() {
                if next == '\\' && quote == '"' {
                    push_toml_escape(&mut value, &mut chars);
                } else if next == quote {
                    break;
                } else {
                    value.push(next);
                }
            }
            if !value.is_empty() {
                items.push(value);
            }
        }
    }
    items
}

fn strip_toml_comment(raw_line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in raw_line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return &raw_line[..idx],
            _ => {}
        }
    }
    raw_line
}

fn contains_closing_bracket(raw: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            ']' if !in_single && !in_double => return true,
            _ => {}
        }
    }
    false
}

fn tokens_enable_tokio_unstable(tokens: &[String]) -> bool {
    tokens
        .windows(2)
        .any(|w| w[0] == "--cfg" && w[1] == "tokio_unstable")
        || tokens.iter().any(|t| t == "--cfg=tokio_unstable")
}

#[derive(Clone, Debug, Default)]
pub struct CargoPrereqQuery<'a> {
    pub manifest_path: Option<&'a Path>,
    pub package_id: Option<&'a cargo_metadata::PackageId>,
    pub package: Option<&'a str>,
    pub features: Option<&'a str>,
    pub no_default_features: bool,
    pub target: Option<&'a str>,
    pub include_dev_deps: bool,
    /// Effective `CARGO_ENCODED_RUSTFLAGS` for the build (e.g. from `--runtime-hooks`),
    /// overriding parent-process environment and config files when set.
    pub effective_rustflags: Option<String>,
}

fn host_target_triple() -> Option<String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = std::process::Command::new(rustc).arg("-vV").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("host: ").map(str::trim))
        .filter(|triple| !triple.is_empty())
        .map(ToOwned::to_owned)
}

/// Checks whether a Cargo target appears to depend on `tokio` and `console-subscriber`
/// and whether `tokio_unstable` is enabled via environment or `.cargo/config.toml`.
#[must_use]
pub fn inspect_tokio_console_prereqs_in_cargo(
    manifest_path: Option<&Path>,
    package: Option<&str>,
) -> Option<TokioPrereqReport> {
    inspect_tokio_console_prereqs_for_query(&CargoPrereqQuery {
        manifest_path,
        package,
        ..CargoPrereqQuery::default()
    })
}

/// Checks Tokio console prerequisites using the selected package, features, target, and dep kinds.
#[must_use]
pub fn inspect_tokio_console_prereqs_for_query(
    query: &CargoPrereqQuery<'_>,
) -> Option<TokioPrereqReport> {
    let mut command = cargo_metadata::MetadataCommand::new();
    if let Some(path) = query.manifest_path {
        command.manifest_path(path);
    }
    if query.no_default_features {
        command.features(cargo_metadata::CargoOpt::NoDefaultFeatures);
    }
    if let Some(features) = query.features {
        let parsed: Vec<String> = features
            .split([',', ' '])
            .filter(|f| !f.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if !parsed.is_empty() {
            command.features(cargo_metadata::CargoOpt::SomeFeatures(parsed));
        }
    }
    // Cargo searches for `.cargo/config.toml` from its invocation directory, not `--manifest-path`.
    let root = std::env::current_dir().ok();
    let resolved_target = query
        .target
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("CARGO_BUILD_TARGET")
                .ok()
                .filter(|t| !t.trim().is_empty())
        })
        .or_else(|| root.as_deref().and_then(config_build_target))
        .or_else(host_target_triple);
    if let Some(target) = resolved_target.as_deref() {
        command.other_options(vec!["--filter-platform".to_owned(), target.to_owned()]);
    }
    let metadata = command.exec().ok()?;
    let target_pkg = if let Some(id) = query.package_id {
        metadata.packages.iter().find(|pkg| &pkg.id == id)?
    } else if let Some(name) = query.package {
        metadata
            .packages
            .iter()
            .find(|pkg| metadata.workspace_members.contains(&pkg.id) && pkg.name.as_str() == name)?
    } else {
        metadata.root_package()?
    };

    let mut has_tokio = false;
    let mut has_console_subscriber = false;
    if let Some(resolve) = &metadata.resolve {
        let mut stack = vec![&target_pkg.id];
        let mut visited = std::collections::BTreeSet::new();
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            if let Some(pkg) = metadata.packages.iter().find(|p| &p.id == id) {
                if pkg.name.as_str() == "tokio" {
                    has_tokio = true;
                } else if pkg.name.as_str() == "console-subscriber" {
                    has_console_subscriber = true;
                }
            }
            if let Some(node) = resolve.nodes.iter().find(|n| &n.id == id) {
                for dep in &node.deps {
                    let allowed = dep.dep_kinds.iter().any(|info| {
                        info.kind == cargo_metadata::DependencyKind::Normal
                            || (query.include_dev_deps
                                && info.kind == cargo_metadata::DependencyKind::Development)
                    });
                    if allowed {
                        stack.push(&dep.pkg);
                    }
                }
            }
        }
    } else {
        for dep in &target_pkg.dependencies {
            let allowed = dep.kind == cargo_metadata::DependencyKind::Normal
                || (query.include_dev_deps
                    && dep.kind == cargo_metadata::DependencyKind::Development);
            if !allowed {
                continue;
            }
            if dep.name == "tokio" {
                has_tokio = true;
            } else if dep.name == "console-subscriber" {
                has_console_subscriber = true;
            }
        }
    }

    let tokio_unstable_enabled = resolve_tokio_unstable_enabled(
        query.effective_rustflags.as_deref(),
        root.as_deref(),
        resolved_target.as_deref(),
    );

    Some(TokioPrereqReport {
        has_tokio,
        has_console_subscriber,
        tokio_unstable_enabled,
    })
}

fn resolve_tokio_unstable_enabled(
    effective_rustflags: Option<&str>,
    root: Option<&Path>,
    resolved_target: Option<&str>,
) -> bool {
    if let Some(effective) = effective_rustflags {
        return env_enables_tokio_unstable(None, Some(effective));
    }
    let encoded_rustflags = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok();
    let rustflags = std::env::var("RUSTFLAGS").ok();
    if encoded_rustflags.is_some() || rustflags.is_some() {
        env_enables_tokio_unstable(rustflags.as_deref(), encoded_rustflags.as_deref())
    } else {
        root.is_some_and(|dir| config_enables_tokio_unstable_for_target(dir, resolved_target))
    }
}

/// Classifies a failed `tokio-console` launch or connection into an actionable message.
#[must_use]
pub fn classify_tokio_failure(stderr: &str, addr: &str, timed_out: bool) -> String {
    let lowered = stderr.to_ascii_lowercase();
    if lowered.contains("tokio_unstable") {
        return "target failed because Tokio was not built with `RUSTFLAGS=\"--cfg tokio_unstable\"`; rebuild the target with `tokio_unstable` and `tokio` feature `tracing`".to_owned();
    }
    if lowered.contains("console_subscriber") || lowered.contains("console-subscriber") {
        return format!(
            "target reported a `console-subscriber` error while connecting to {addr}: {}",
            stderr.trim()
        );
    }
    if lowered.contains("unimplemented") || lowered.contains("decode") || lowered.contains("prost")
    {
        return format!(
            "protocol mismatch while reading `console-api` gRPC stream from {addr}; verify target `console-subscriber` matches Hot Lap's `console-api` minor version"
        );
    }
    if timed_out {
        return format!(
            "timed out waiting for `console-subscriber` gRPC listener at {addr}; confirm the target enables `tokio` feature `tracing`, builds with `RUSTFLAGS=\"--cfg tokio_unstable\"`, and calls `console_subscriber::init()`"
        );
    }
    if stderr.trim().is_empty()
        || lowered == "transport error"
        || lowered.contains("connection refused")
        || lowered.contains("connect error")
    {
        format!(
            "could not connect to `console-subscriber` at {addr}; verify the target enables `tokio` feature `tracing`, builds with `RUSTFLAGS=\"--cfg tokio_unstable\"`, and calls `console_subscriber::init()`"
        )
    } else {
        format!(
            "failed to connect to `console-subscriber` at {addr}: {}",
            stderr.trim()
        )
    }
}

#[must_use]
pub fn probe_tokio_console(request: &ProfileRequest) -> AsyncProbeResult {
    if !cfg!(feature = "tokio-console") {
        return AsyncProbeResult::Unavailable {
            reason: "hotlap was built without the `tokio-console` feature".to_owned(),
            remediation: "rebuild or install with `cargo install hotlap --features tokio-console`, or use `--async-backend os-threads`".to_owned(),
        };
    }

    if let Some(raw_addr) = request.tokio_console_addr.as_deref() {
        return match AsyncEndpoint::parse(raw_addr) {
            Ok(endpoint) => {
                if !request.command.is_empty()
                    && matches!(endpoint, AsyncEndpoint::UnixSocket(_))
                {
                    return AsyncProbeResult::Unavailable {
                        reason: "Unix socket endpoints are supported for attach mode only; stock console-subscriber parses TOKIO_CONSOLE_BIND as HOST:PORT".to_owned(),
                        remediation: "use an http://host:port address when launching a command, or attach without a command".to_owned(),
                    };
                }
                AsyncProbeResult::Available {
                    runtime: AsyncRuntimeKind::Tokio,
                    endpoint: Some(endpoint),
                    reason: format!("explicit --tokio-console-addr {raw_addr}"),
                }
            }
            Err(error) => AsyncProbeResult::Unavailable {
                reason: error,
                remediation: "pass a valid URI such as http://127.0.0.1:6669 or file://localhost/path/to/console.sock".to_owned(),
            },
        };
    }

    if let Ok(bind) = std::env::var(TOKIO_CONSOLE_BIND_ENV)
        && !bind.trim().is_empty()
    {
        return match AsyncEndpoint::parse(&bind) {
            Ok(endpoint) => AsyncProbeResult::Available {
                runtime: AsyncRuntimeKind::Tokio,
                endpoint: Some(endpoint),
                reason: format!("{TOKIO_CONSOLE_BIND_ENV} is set to {bind}"),
            },
            Err(error) => AsyncProbeResult::Unavailable {
                reason: error,
                remediation: format!("fix {TOKIO_CONSOLE_BIND_ENV} or pass --tokio-console-addr"),
            },
        };
    }

    if request.async_backend == Some(AsyncBackendChoice::TokioConsole) {
        return AsyncProbeResult::Available {
            runtime: AsyncRuntimeKind::Tokio,
            endpoint: None,
            reason: "explicit --async-backend tokio-console".to_owned(),
        };
    }

    AsyncProbeResult::Unavailable {
        reason: "no task-level async source configured".to_owned(),
        remediation: "instrument the Tokio app with `console-subscriber` + `RUSTFLAGS=\"--cfg tokio_unstable\"` and pass `--async-backend tokio-console` or `--tokio-console-addr <URI>`".to_owned(),
    }
}

#[cfg(test)]
mod rustflags_toml_tests {
    use super::{parse_rustflags_value, parse_toml_string_array};

    #[test]
    fn decodes_toml_basic_string_escapes_in_rustflags() {
        let (is_array, tokens) = parse_rustflags_value(r#""--cfg mode=\"fast\"""#);
        assert!(!is_array);
        assert_eq!(tokens, vec!["--cfg", r#"mode="fast""#]);

        let literal = parse_rustflags_value(r#"'--cfg mode=\"raw\"'"#);
        assert!(!literal.0);
        assert_eq!(literal.1, vec!["--cfg", r#"mode=\"raw\""#]);

        let array = parse_toml_string_array(r#""--cfg", "mode=\"fast\"", "path\\to\\file""#);
        assert_eq!(array, vec!["--cfg", r#"mode="fast""#, r"path\to\file"]);
    }

    #[test]
    fn joins_distinct_matching_target_sections_mixed_and_scalar() {
        let cfg_atoms: std::collections::BTreeSet<String> =
            ["unix".to_owned()].into_iter().collect();
        let mixed = r#"
[target.x86_64-unknown-linux-gnu]
rustflags = ["--cfg", "triple_flag"]

[target.'cfg(unix)']
rustflags = "--cfg cfg_flag"
"#;
        let (target_flags, _) = super::extract_cargo_config_rustflags(
            mixed,
            Some("x86_64-unknown-linux-gnu"),
            Some(&cfg_atoms),
        );
        assert_eq!(
            target_flags,
            Some((
                false,
                vec![
                    "--cfg".to_owned(),
                    "triple_flag".to_owned(),
                    "--cfg".to_owned(),
                    "cfg_flag".to_owned(),
                ]
            ))
        );

        let two_scalars = r#"
[target.x86_64-unknown-linux-gnu]
rustflags = "--cfg first_flag"

[target.'cfg(unix)']
rustflags = "--cfg second_flag"
"#;
        let (target_flags, _) = super::extract_cargo_config_rustflags(
            two_scalars,
            Some("x86_64-unknown-linux-gnu"),
            Some(&cfg_atoms),
        );
        assert_eq!(
            target_flags,
            Some((
                false,
                vec![
                    "--cfg".to_owned(),
                    "first_flag".to_owned(),
                    "--cfg".to_owned(),
                    "second_flag".to_owned(),
                ]
            ))
        );
    }
}
