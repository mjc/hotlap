//! V8 Inspector and `DevTools` Protocol (`CDP`) capture support.
//!
//! This module plans captures, discovers debugging targets, frames `WebSocket`
//! messages, and parses the profile payloads returned by `Node.js`, `Deno`,
//! `Ardia`, and generic `CDP` browser endpoints. It never starts, restarts, or
//! rewrites a user's workload: launch planners only add flags that the user has
//! not already supplied.
//!
//! `Ardia` is the primary managed browser target because it drives the user's
//! existing browser session. `Chromium` remains a generic `CDP` fallback for
//! `--cdp-url`, `/json/list`, and any other `CDP`-compatible endpoint.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

/// Default `Ardia` executable name resolved through `PATH`.
pub const ARDIA_DEFAULT_PROGRAM: &str = "ardia";

/// Largest `WebSocket` payload accepted by the decoder.
pub const MAX_WS_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;

/// Largest HTTP response body accepted by the discovery client.
pub const MAX_HTTP_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Default loopback inspector port used by `Node.js` when only `--inspect` is given.
pub const DEFAULT_NODE_INSPECTOR_PORT: u16 = 9229;

/// Default loopback debugging port used by `Chromium` when only the flag is given.
pub const DEFAULT_CHROMIUM_DEBUGGING_PORT: u16 = 9222;

/// Failure while planning, probing, framing, or parsing a `V8`/`CDP` capture.
#[derive(Debug)]
pub enum CdpError {
    /// Transport or filesystem failure.
    Io(std::io::Error),
    /// A JSON payload was not valid JSON or had an unexpected shape.
    Json(serde_json::Error),
    /// A protocol-level violation, such as a malformed `WebSocket` frame.
    Protocol(String),
    /// The runtime, endpoint, or inspector is not available.
    Unavailable(String),
    /// The discovery endpoint answered with a non-success HTTP status.
    Http {
        /// HTTP status code.
        status: u16,
        /// Requested path.
        path: String,
        /// Short response detail.
        detail: String,
    },
}

impl fmt::Display for CdpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Json(error) => write!(f, "invalid JSON: {error}"),
            Self::Protocol(detail) => write!(f, "protocol error: {detail}"),
            Self::Unavailable(detail) => write!(f, "unavailable: {detail}"),
            Self::Http {
                status,
                path,
                detail,
            } => write!(f, "HTTP {status} for {path}: {detail}"),
        }
    }
}

impl std::error::Error for CdpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Protocol(_) | Self::Unavailable(_) | Self::Http { .. } => None,
        }
    }
}

impl From<std::io::Error> for CdpError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for CdpError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

fn protocol(detail: impl Into<String>) -> CdpError {
    CdpError::Protocol(detail.into())
}

// ---------------------------------------------------------------------------
// Runtime detection
// ---------------------------------------------------------------------------

/// A `JavaScript`/`WebAssembly` runtime or browser target that can expose a
/// `V8` inspector.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum JsWasmRuntimeKind {
    /// `Node.js`.
    Node,
    /// `Deno`.
    Deno,
    /// `Bun`.
    Bun,
    /// `Ardia`, which drives the user's existing browser over `CDP`.
    Ardia,
    /// A generic `CDP`-compatible browser target, including `Chromium`, Chrome,
    /// Edge, and any other endpoint exposing `/json/list`.
    Chromium,
    /// No runtime could be identified.
    Unknown,
}

impl JsWasmRuntimeKind {
    /// Stable lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Deno => "deno",
            Self::Bun => "bun",
            Self::Ardia => "ardia",
            Self::Chromium => "chromium",
            Self::Unknown => "unknown",
        }
    }

    /// Whether this runtime exposes a `V8` inspector.
    #[must_use]
    pub const fn exposes_v8_inspector(self) -> bool {
        !matches!(self, Self::Unknown)
    }

    /// Detects a runtime from an executable token such as `node` or
    /// `/usr/local/bin/deno`.
    #[must_use]
    pub fn detect_program(program: &str) -> Option<Self> {
        let name = program_base_name(program).to_ascii_lowercase();
        let kind = match name.as_str() {
            "node" | "nodejs" | "node.exe" => Self::Node,
            "deno" | "deno.exe" => Self::Deno,
            "bun" | "bun.exe" => Self::Bun,
            "ardia" | "ardia.exe" => Self::Ardia,
            "chromium"
            | "chromium-browser"
            | "chrome"
            | "chrome-headless-shell"
            | "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "msedge"
            | "microsoft-edge"
            | "microsoft-edge-stable"
            | "headless_shell"
            | "brave"
            | "brave-browser"
            | "electron" => Self::Chromium,
            _ => return None,
        };
        Some(kind)
    }

    /// Detects a runtime from a launch command line.
    ///
    /// The executable name wins. Without one, inspector flags identify `Node`,
    /// and `CDP` URLs or browser debugging flags identify a generic browser.
    #[must_use]
    pub fn detect_command(command: &[String]) -> Self {
        for token in command {
            if let Some(kind) = Self::detect_program(token) {
                return kind;
            }
        }
        if command
            .iter()
            .any(|arg| arg.starts_with("--inspect") || arg == "--inspect-port")
        {
            return Self::Node;
        }
        for arg in command {
            if let Some(kind) = Self::detect_url(arg) {
                return kind;
            }
            if is_browser_debug_flag(arg) {
                return Self::Chromium;
            }
        }
        Self::Unknown
    }

    /// Detects a runtime from an inspector or `CDP` URL.
    ///
    /// `ws://` and `/json/list` style endpoints are treated as generic `CDP`
    /// browser targets; callers that already know they talk to `Node.js`
    /// should keep that knowledge instead of relying on the URL alone.
    #[must_use]
    pub fn detect_url(url: &str) -> Option<Self> {
        let trimmed = url.trim();
        if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
            return Some(Self::Chromium);
        }
        if trimmed.starts_with("devtools://") || trimmed.starts_with("chrome://") {
            return Some(Self::Chromium);
        }
        if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
            && (trimmed.contains("/json/list") || trimmed.contains("/json/version"))
        {
            return Some(Self::Chromium);
        }
        None
    }
}

fn program_base_name(program: &str) -> &str {
    program
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(program)
}

fn is_browser_debug_flag(arg: &str) -> bool {
    arg == "--remote-debugging-port"
        || arg.starts_with("--remote-debugging-port=")
        || arg == "--remote-debugging-pipe"
        || arg.starts_with("--remote-debugging-pipe=")
        || arg == "--cdp-url"
        || arg.starts_with("--cdp-url=")
}

// ---------------------------------------------------------------------------
// Launch planning
// ---------------------------------------------------------------------------

/// Where a capture will find the inspector endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InspectorEndpoint {
    /// The runtime assigns a loopback port; read it from stderr or discovery.
    LoopbackEphemeral,
    /// A user-supplied endpoint, preserved verbatim.
    Existing(String),
    /// The runtime communicates over stdio instead of a port.
    Pipe,
    /// No endpoint was configured or detected.
    NotConfigured,
}

impl InspectorEndpoint {
    /// Human-readable form for diagnostics.
    #[must_use]
    pub fn as_label(&self) -> String {
        match self {
            Self::LoopbackEphemeral => "loopback ephemeral port".to_string(),
            Self::Existing(endpoint) => endpoint.clone(),
            Self::Pipe => "stdio pipe".to_string(),
            Self::NotConfigured => "not configured".to_string(),
        }
    }
}

/// A non-destructive launch command plan for a `V8` runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchPlan {
    /// Detected runtime.
    pub runtime: JsWasmRuntimeKind,
    /// Executable token, which may be a wrapper such as `env`.
    pub program: String,
    /// Arguments after the executable, including injected flags.
    pub args: Vec<String>,
    /// Flags added by the planner, in injection order.
    pub injected_args: Vec<String>,
    /// Inspector endpoint the plan will use.
    pub endpoint: InspectorEndpoint,
    /// Non-fatal notes about flags that were not injected.
    pub diagnostics: Vec<String>,
}

impl LaunchPlan {
    /// Full command line including the executable.
    #[must_use]
    pub fn command(&self) -> Vec<String> {
        std::iter::once(self.program.clone())
            .chain(self.args.iter().cloned())
            .collect()
    }

    /// Whether the plan needed no changes.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        self.injected_args.is_empty()
    }
}

/// `Node.js` launch options.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NodeLaunchOptions {
    /// Request Linux `--perf-prof` CPU sampling.
    pub perf_prof: bool,
    /// Request Linux `--perf-prof-unwinding-info`, which is paired with
    /// `--perf-prof`.
    pub perf_prof_unwinding_info: bool,
    /// Target operating system for capability checks. Defaults to the host.
    pub target_os: Option<String>,
}

/// Browser launch options used for generic `CDP` targets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChromiumLaunchOptions {
    /// Add a headless flag when the user has not supplied one.
    pub headless: bool,
    /// Explicit profile directory. When absent, an ephemeral directory is
    /// allocated under the system temporary directory.
    pub user_data_dir: Option<PathBuf>,
}

impl Default for ChromiumLaunchOptions {
    fn default() -> Self {
        Self {
            headless: true,
            user_data_dir: None,
        }
    }
}

/// Options for [`plan_launch`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LaunchOptions {
    /// `Node.js` specific options.
    pub node: NodeLaunchOptions,
    /// Generic browser options.
    pub chromium: ChromiumLaunchOptions,
}

/// Plans a launch for the runtime detected in `command`.
#[must_use]
pub fn plan_launch(command: &[String], options: &LaunchOptions) -> LaunchPlan {
    plan_launch_for(command, JsWasmRuntimeKind::detect_command(command), options)
}

/// Plans a launch for an explicitly selected runtime.
#[must_use]
pub fn plan_launch_for(
    command: &[String],
    runtime: JsWasmRuntimeKind,
    options: &LaunchOptions,
) -> LaunchPlan {
    match runtime {
        JsWasmRuntimeKind::Node => plan_node_launch(command, &options.node),
        JsWasmRuntimeKind::Deno => plan_deno_launch(command),
        JsWasmRuntimeKind::Ardia => plan_ardia_launch(command),
        JsWasmRuntimeKind::Chromium => plan_chromium_launch(command, &options.chromium),
        JsWasmRuntimeKind::Bun => unmanaged_launch(
            command,
            JsWasmRuntimeKind::Bun,
            "Bun inspector capture is not managed; pass --inspect yourself to keep your own settings",
        ),
        JsWasmRuntimeKind::Unknown => unmanaged_launch(
            command,
            JsWasmRuntimeKind::Unknown,
            "could not identify a V8 runtime from the command line",
        ),
    }
}

/// Plans a `Node.js` launch without overwriting user inspector flags.
///
/// `--inspect=127.0.0.1:0` is added only when no `--inspect*` flag exists.
/// Linux `--perf-prof` flags are added only when requested and absent.
#[must_use]
pub fn plan_node_launch(command: &[String], options: &NodeLaunchOptions) -> LaunchPlan {
    let mut injected = Vec::new();
    let mut diagnostics = Vec::new();

    let has_inspect = command.iter().any(|arg| arg.starts_with("--inspect"));
    let endpoint = if has_inspect {
        InspectorEndpoint::Existing(existing_inspect_endpoint(command))
    } else {
        injected.push("--inspect=127.0.0.1:0".to_string());
        InspectorEndpoint::LoopbackEphemeral
    };

    let target_os = options.target_os.as_deref().unwrap_or(std::env::consts::OS);
    let wants_perf = options.perf_prof || options.perf_prof_unwinding_info;
    let has_perf = command.iter().any(|arg| arg == "--perf-prof");
    let has_unwinding = command
        .iter()
        .any(|arg| arg == "--perf-prof-unwinding-info");
    if wants_perf {
        if target_os == "linux" {
            if !has_perf {
                injected.push("--perf-prof".to_string());
            }
            if options.perf_prof_unwinding_info && !has_unwinding {
                injected.push("--perf-prof-unwinding-info".to_string());
            }
        } else {
            diagnostics.push(format!(
                "--perf-prof is only supported on Linux (target {target_os}); no Node perf flags were injected"
            ));
        }
    } else if has_unwinding && !has_perf {
        diagnostics.push(
            "user supplied --perf-prof-unwinding-info without --perf-prof; left unchanged"
                .to_string(),
        );
    }

    finish_launch(
        command,
        JsWasmRuntimeKind::Node,
        injected,
        endpoint,
        diagnostics,
    )
}

/// Plans a `Deno` launch without overwriting user inspector flags.
#[must_use]
pub fn plan_deno_launch(command: &[String]) -> LaunchPlan {
    let mut injected = Vec::new();
    let has_inspect = command.iter().any(|arg| arg.starts_with("--inspect"));
    let endpoint = if has_inspect {
        InspectorEndpoint::Existing(existing_inspect_endpoint(command))
    } else {
        injected.push("--inspect=127.0.0.1:0".to_string());
        InspectorEndpoint::LoopbackEphemeral
    };
    finish_launch(
        command,
        JsWasmRuntimeKind::Deno,
        injected,
        endpoint,
        Vec::new(),
    )
}

/// Plans an `Ardia` browser capture.
///
/// `Ardia` drives the user's existing browser, so no inspector or debugging
/// flags are injected into the command. Use [`ArdiaCommand`] to build the
/// `ardia browse cdp`, `profiler`, `trace`, and `perf` invocations.
#[must_use]
pub fn plan_ardia_launch(command: &[String]) -> LaunchPlan {
    let endpoint = command.iter().find_map(|arg| cdp_url_from_arg(arg)).map_or(
        InspectorEndpoint::NotConfigured,
        InspectorEndpoint::Existing,
    );
    let diagnostics = if matches!(endpoint, InspectorEndpoint::NotConfigured) {
        vec![
            "Ardia manages the browser connection; pass --cdp-url only to target an explicit CDP endpoint"
                .to_string(),
        ]
    } else {
        Vec::new()
    };
    finish_launch(
        command,
        JsWasmRuntimeKind::Ardia,
        Vec::new(),
        endpoint,
        diagnostics,
    )
}

/// Plans a generic browser launch without overwriting user debugging flags.
///
/// The planner adds `--remote-debugging-port=0`, an ephemeral
/// `--user-data-dir`, and `--headless=new` only when the corresponding user
/// flag is absent.
#[must_use]
pub fn plan_chromium_launch(command: &[String], options: &ChromiumLaunchOptions) -> LaunchPlan {
    let mut injected = Vec::new();

    let has_debug_port = command.iter().any(|arg| {
        arg == "--remote-debugging-port"
            || arg.starts_with("--remote-debugging-port=")
            || arg == "--remote-debugging-pipe"
            || arg.starts_with("--remote-debugging-pipe=")
    });
    let endpoint = if has_debug_port {
        chromium_endpoint(command)
    } else {
        injected.push("--remote-debugging-port=0".to_string());
        InspectorEndpoint::LoopbackEphemeral
    };

    let has_user_data_dir = command
        .iter()
        .any(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="));
    if !has_user_data_dir {
        let directory = options
            .user_data_dir
            .clone()
            .unwrap_or_else(ephemeral_user_data_dir);
        injected.push(format!("--user-data-dir={}", directory.display()));
    }

    let has_headless = command
        .iter()
        .any(|arg| arg == "--headless" || arg.starts_with("--headless="));
    if options.headless && !has_headless {
        injected.push("--headless=new".to_string());
    }

    finish_launch(
        command,
        JsWasmRuntimeKind::Chromium,
        injected,
        endpoint,
        Vec::new(),
    )
}

fn unmanaged_launch(
    command: &[String],
    runtime: JsWasmRuntimeKind,
    diagnostic: &str,
) -> LaunchPlan {
    finish_launch(
        command,
        runtime,
        Vec::new(),
        generic_endpoint(command),
        vec![diagnostic.to_string()],
    )
}

fn finish_launch(
    command: &[String],
    runtime: JsWasmRuntimeKind,
    injected: Vec<String>,
    endpoint: InspectorEndpoint,
    diagnostics: Vec<String>,
) -> LaunchPlan {
    let (program, args) = inject_after_runtime(command, runtime, &injected);
    LaunchPlan {
        runtime,
        program,
        args,
        injected_args: injected,
        endpoint,
        diagnostics,
    }
}

fn inject_after_runtime(
    command: &[String],
    runtime: JsWasmRuntimeKind,
    injected: &[String],
) -> (String, Vec<String>) {
    let mut tokens = command.iter();
    let program = tokens.next().cloned().unwrap_or_default();
    let mut args: Vec<String> = tokens.cloned().collect();
    if injected.is_empty() {
        return (program, args);
    }
    let runtime_offset = command
        .iter()
        .skip(1)
        .position(|token| JsWasmRuntimeKind::detect_program(token) == Some(runtime))
        .map_or(0, |index| index + 1);
    args.splice(runtime_offset..runtime_offset, injected.iter().cloned());
    (program, args)
}

fn existing_inspect_endpoint(command: &[String]) -> String {
    for (index, arg) in command.iter().enumerate() {
        if let Some(value) = arg
            .strip_prefix("--inspect=")
            .or_else(|| arg.strip_prefix("--inspect-brk="))
            .or_else(|| arg.strip_prefix("--inspect-port="))
        {
            return normalize_host_port(value);
        }
        if arg == "--inspect-port"
            && let Some(value) = command.get(index + 1)
        {
            return normalize_host_port(value);
        }
        if arg == "--inspect" || arg == "--inspect-brk" || arg == "--inspect-wait" {
            return format!("127.0.0.1:{DEFAULT_NODE_INSPECTOR_PORT}");
        }
    }
    format!("127.0.0.1:{DEFAULT_NODE_INSPECTOR_PORT}")
}

fn normalize_host_port(value: &str) -> String {
    if !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()) {
        format!("127.0.0.1:{value}")
    } else {
        value.to_string()
    }
}

fn chromium_endpoint(command: &[String]) -> InspectorEndpoint {
    for (index, arg) in command.iter().enumerate() {
        if arg.starts_with("--remote-debugging-pipe") {
            return InspectorEndpoint::Pipe;
        }
        if let Some(value) = arg.strip_prefix("--remote-debugging-port=") {
            return debug_port_endpoint(value);
        }
        if arg == "--remote-debugging-port"
            && let Some(value) = command.get(index + 1)
        {
            return debug_port_endpoint(value);
        }
    }
    InspectorEndpoint::NotConfigured
}

fn debug_port_endpoint(value: &str) -> InspectorEndpoint {
    match value.parse::<u16>() {
        Ok(0) | Err(_) => InspectorEndpoint::LoopbackEphemeral,
        Ok(port) => InspectorEndpoint::Existing(format!("http://127.0.0.1:{port}")),
    }
}

fn generic_endpoint(command: &[String]) -> InspectorEndpoint {
    if command.iter().any(|arg| arg.starts_with("--inspect")) {
        return InspectorEndpoint::Existing(existing_inspect_endpoint(command));
    }
    chromium_endpoint(command)
}

fn cdp_url_from_arg(arg: &str) -> Option<String> {
    if let Some(value) = arg.strip_prefix("--cdp-url=") {
        return Some(value.to_string());
    }
    if (arg.starts_with("ws://") || arg.starts_with("wss://") || arg.starts_with("http://"))
        && (arg.contains("/devtools/") || arg.contains("/json/") || arg.starts_with("ws://"))
    {
        return Some(arg.to_string());
    }
    None
}

fn ephemeral_user_data_dir() -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    std::env::temp_dir().join(format!(
        "hotlap-cdp-{}-{nanos}-{sequence}",
        std::process::id()
    ))
}

// ---------------------------------------------------------------------------
// Ardia command planning
// ---------------------------------------------------------------------------

/// A single `Ardia` subcommand invocation without the executable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArdiaCommand {
    /// Arguments passed to `ardia`, starting with `browse` or `tabs`.
    pub args: Vec<String>,
}

impl ArdiaCommand {
    fn new(args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// `ardia browse cdp <method>`.
    #[must_use]
    pub fn cdp(method: &str) -> Self {
        Self::new(["browse", "cdp", method])
    }

    /// `ardia browse cdp <method> '<json>'`.
    #[must_use]
    pub fn cdp_with_params(method: &str, params: &Value) -> Self {
        Self::new(["browse", "cdp", method, &params.to_string()])
    }

    /// Adds `--target browser|<tab>` to a `cdp` command.
    #[must_use]
    pub fn with_target(mut self, target: &str) -> Self {
        self.args
            .extend(["--target".to_string(), target.to_string()]);
        self
    }

    /// Adds `--cdp-session <sessionId>` to a `cdp` command.
    #[must_use]
    pub fn with_session(mut self, session: &str) -> Self {
        self.args
            .extend(["--cdp-session".to_string(), session.to_string()]);
        self
    }

    /// Adds `--param key=value`.
    #[must_use]
    pub fn with_param(mut self, key: &str, value: &str) -> Self {
        self.args
            .extend(["--param".to_string(), format!("{key}={value}")]);
        self
    }

    /// Adds `--param key:=<json>`.
    #[must_use]
    pub fn with_json_param(mut self, key: &str, value: &Value) -> Self {
        self.args
            .extend(["--param".to_string(), format!("{key}:={value}")]);
        self
    }

    /// `ardia browse cdp events`.
    #[must_use]
    pub fn cdp_events() -> Self {
        Self::new(["browse", "cdp", "events"])
    }

    /// `ardia browse cdp wait`.
    #[must_use]
    pub fn cdp_wait() -> Self {
        Self::new(["browse", "cdp", "wait"])
    }

    /// `ardia browse cdp session`.
    #[must_use]
    pub fn cdp_session() -> Self {
        Self::new(["browse", "cdp", "session"])
    }

    /// `ardia browse cdp reset`.
    #[must_use]
    pub fn cdp_reset() -> Self {
        Self::new(["browse", "cdp", "reset"])
    }

    /// `ardia browse profiler start [--categories ...]`.
    #[must_use]
    pub fn profiler_start(categories: &[String]) -> Self {
        let mut command = Self::new(["browse", "profiler", "start"]);
        command.push_categories(categories);
        command
    }

    /// `ardia browse profiler stop [path]`.
    #[must_use]
    pub fn profiler_stop(path: Option<&Path>) -> Self {
        let mut command = Self::new(["browse", "profiler", "stop"]);
        command.push_optional_path(path);
        command
    }

    /// `ardia browse trace start [--categories ...]`.
    #[must_use]
    pub fn trace_start(categories: &[String]) -> Self {
        let mut command = Self::new(["browse", "trace", "start"]);
        command.push_categories(categories);
        command
    }

    /// `ardia browse trace stop [path]`.
    #[must_use]
    pub fn trace_stop(path: Option<&Path>) -> Self {
        let mut command = Self::new(["browse", "trace", "stop"]);
        command.push_optional_path(path);
        command
    }

    /// `ardia browse perf trace [--duration ...] [--reload] [--out ...]`.
    #[must_use]
    pub fn perf_trace(options: &ArdiaPerfTraceOptions) -> Self {
        let mut command = Self::new(["browse", "perf", "trace"]);
        if let Some(duration) = &options.duration {
            command
                .args
                .extend(["--duration".to_string(), duration.clone()]);
        }
        if options.reload {
            command.args.push("--reload".to_string());
        }
        if let Some(out) = &options.out {
            command
                .args
                .extend(["--out".to_string(), out.display().to_string()]);
        }
        command
    }

    /// `ardia tabs --usage`.
    #[must_use]
    pub fn tabs_usage() -> Self {
        Self::new(["tabs", "--usage"])
    }

    /// `ardia tabs --pid <pid>`.
    #[must_use]
    pub fn tabs_pid(pid: u32) -> Self {
        Self::new(["tabs", "--pid", &pid.to_string()])
    }

    /// Full command line including the executable.
    #[must_use]
    pub fn command(&self, program: &str) -> Vec<String> {
        std::iter::once(program.to_string())
            .chain(self.args.iter().cloned())
            .collect()
    }

    fn push_categories(&mut self, categories: &[String]) {
        if !categories.is_empty() {
            self.args.push("--categories".to_string());
            self.args.push(categories.join(","));
        }
    }

    fn push_optional_path(&mut self, path: Option<&Path>) {
        if let Some(path) = path {
            self.args.push(path.display().to_string());
        }
    }
}

/// `ardia browse perf trace` options.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ArdiaPerfTraceOptions {
    /// Duration such as `5s`.
    pub duration: Option<String>,
    /// Reload the page before tracing.
    pub reload: bool,
    /// Destination JSON file.
    pub out: Option<PathBuf>,
}

/// Which `Ardia` capture to plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArdiaCaptureKind {
    /// `Profiler` based CPU profile.
    CpuProfile,
    /// Browser tracing.
    Trace,
    /// Chrome performance trace.
    PerfTrace,
}

/// Options shared by `Ardia` capture plans.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArdiaCaptureOptions {
    /// `ardia` executable.
    pub program: String,
    /// Trace or profiler categories.
    pub categories: Vec<String>,
    /// Output file for `stop` or `--out`.
    pub output_path: Option<PathBuf>,
    /// Duration for `perf trace`.
    pub duration: Option<String>,
    /// Reload before `perf trace`.
    pub reload: bool,
}

impl Default for ArdiaCaptureOptions {
    fn default() -> Self {
        Self {
            program: ARDIA_DEFAULT_PROGRAM.to_string(),
            categories: Vec::new(),
            output_path: None,
            duration: None,
            reload: false,
        }
    }
}

/// A planned sequence of `Ardia` commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArdiaCapturePlan {
    /// Executable used for every command.
    pub program: String,
    /// Commands in execution order. `perf trace` is a single command.
    pub commands: Vec<ArdiaCommand>,
    /// Non-fatal planning notes.
    pub diagnostics: Vec<String>,
}

impl ArdiaCapturePlan {
    /// Full command lines, executable included.
    #[must_use]
    pub fn command_lines(&self) -> Vec<Vec<String>> {
        self.commands
            .iter()
            .map(|command| command.command(&self.program))
            .collect()
    }
}

/// Plans an `Ardia` capture without touching the browser session.
#[must_use]
pub fn plan_ardia_capture(
    kind: ArdiaCaptureKind,
    options: &ArdiaCaptureOptions,
) -> ArdiaCapturePlan {
    let path = options.output_path.as_deref();
    let commands = match kind {
        ArdiaCaptureKind::CpuProfile => vec![
            ArdiaCommand::profiler_start(&options.categories),
            ArdiaCommand::profiler_stop(path),
        ],
        ArdiaCaptureKind::Trace => vec![
            ArdiaCommand::trace_start(&options.categories),
            ArdiaCommand::trace_stop(path),
        ],
        ArdiaCaptureKind::PerfTrace => vec![ArdiaCommand::perf_trace(&ArdiaPerfTraceOptions {
            duration: options.duration.clone(),
            reload: options.reload,
            out: options.output_path.clone(),
        })],
    };
    ArdiaCapturePlan {
        program: options.program.clone(),
        commands,
        diagnostics: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Target discovery
// ---------------------------------------------------------------------------

/// `/json/version` payload.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct BrowserVersion {
    /// Browser or runtime name.
    #[serde(rename = "Browser", default)]
    pub browser: String,
    /// `DevTools` protocol version.
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: Option<String>,
    /// User agent string.
    #[serde(rename = "User-Agent", default)]
    pub user_agent: Option<String>,
    /// V8 version.
    #[serde(rename = "V8-Version", default)]
    pub v8_version: Option<String>,
    /// Browser-level debugger URL.
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub websocket_debugger_url: Option<String>,
}

impl BrowserVersion {
    /// Parses a `/json/version` body.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Json`] when the body is not valid JSON.
    pub fn from_json(text: &str) -> Result<Self, CdpError> {
        Ok(serde_json::from_str(text)?)
    }
}

/// Category used to split `/json/list` targets.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum TargetCategory {
    /// A page or tab.
    Page,
    /// A dedicated or shared worker.
    Worker,
    /// A service worker.
    ServiceWorker,
    /// A `Node.js` inspector target.
    Node,
    /// Anything else, such as a browser target or webview.
    Other,
}

impl TargetCategory {
    /// Stable lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Worker => "worker",
            Self::ServiceWorker => "service_worker",
            Self::Node => "node",
            Self::Other => "other",
        }
    }

    fn from_target_type(target_type: &str) -> Self {
        match target_type {
            "page" | "tab" => Self::Page,
            "worker" | "shared_worker" => Self::Worker,
            "service_worker" => Self::ServiceWorker,
            "node" => Self::Node,
            _ => Self::Other,
        }
    }
}

/// One entry from `/json/list`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevToolsTarget {
    /// Target identifier.
    pub id: String,
    /// Raw `type` field.
    pub target_type: String,
    /// Human-readable title.
    pub title: String,
    /// Target URL.
    pub url: String,
    /// Debugger URL, when the target accepts an attach.
    pub websocket_url: Option<String>,
    /// Whether another client is already attached.
    pub attached: bool,
}

impl DevToolsTarget {
    /// Category derived from the raw target type.
    #[must_use]
    pub fn category(&self) -> TargetCategory {
        TargetCategory::from_target_type(&self.target_type)
    }

    /// Whether the target exposes a `WebSocket` debugger URL.
    #[must_use]
    pub fn is_attachable(&self) -> bool {
        self.websocket_url.is_some()
    }
}

#[derive(Deserialize)]
struct RawTarget {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    websocket_url: Option<String>,
    #[serde(default)]
    attached: bool,
}

impl From<RawTarget> for DevToolsTarget {
    fn from(raw: RawTarget) -> Self {
        Self {
            id: raw.id,
            target_type: raw.target_type,
            title: raw.title,
            url: raw.url,
            websocket_url: raw.websocket_url,
            attached: raw.attached,
        }
    }
}

/// Parsed `/json/version` and `/json/list` contents.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TargetInventory {
    /// Version payload, when discovery fetched it.
    pub version: Option<BrowserVersion>,
    /// All targets in server order.
    pub targets: Vec<DevToolsTarget>,
    /// Non-fatal discovery notes.
    pub diagnostics: Vec<String>,
}

impl TargetInventory {
    /// Parses a `/json/list` array.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Json`] for invalid JSON and
    /// [`CdpError::Protocol`] when the payload is not an array.
    pub fn from_json_list(text: &str) -> Result<Self, CdpError> {
        let value: Value = serde_json::from_str(text)?;
        Self::from_value(&value)
    }

    /// Parses a `/json/list` value.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the payload is not an array or an
    /// entry has the wrong shape.
    pub fn from_value(value: &Value) -> Result<Self, CdpError> {
        if !value.is_array() {
            return Err(protocol(
                "/json/list response was not a JSON array of targets",
            ));
        }
        let raw: Vec<RawTarget> = serde_json::from_value(value.clone())?;
        Ok(Self {
            version: None,
            targets: raw.into_iter().map(DevToolsTarget::from).collect(),
            diagnostics: Vec::new(),
        })
    }

    /// Targets in one category.
    #[must_use]
    pub fn by_category(&self, category: TargetCategory) -> Vec<&DevToolsTarget> {
        self.targets
            .iter()
            .filter(|target| target.category() == category)
            .collect()
    }

    /// Page targets.
    #[must_use]
    pub fn pages(&self) -> Vec<&DevToolsTarget> {
        self.by_category(TargetCategory::Page)
    }

    /// Dedicated and shared worker targets.
    #[must_use]
    pub fn workers(&self) -> Vec<&DevToolsTarget> {
        self.by_category(TargetCategory::Worker)
    }

    /// Service worker targets.
    #[must_use]
    pub fn service_workers(&self) -> Vec<&DevToolsTarget> {
        self.by_category(TargetCategory::ServiceWorker)
    }

    /// `Node.js` inspector targets.
    #[must_use]
    pub fn node_targets(&self) -> Vec<&DevToolsTarget> {
        self.by_category(TargetCategory::Node)
    }

    /// Attachable targets, optionally including workers.
    #[must_use]
    pub fn attachable(&self, include_workers: bool) -> Vec<&DevToolsTarget> {
        self.targets
            .iter()
            .filter(|target| target.is_attachable())
            .filter(|target| {
                include_workers
                    || !matches!(
                        target.category(),
                        TargetCategory::Worker | TargetCategory::ServiceWorker
                    )
            })
            .collect()
    }
}

/// Minimal HTTP response used by target discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    /// Status code.
    pub status: u16,
    /// Reason phrase.
    pub reason: String,
    /// Header names lowercased.
    pub headers: BTreeMap<String, String>,
    /// Raw body.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Case-insensitive header lookup.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Body as UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the body is not UTF-8.
    pub fn body_text(&self) -> Result<&str, CdpError> {
        std::str::from_utf8(&self.body)
            .map_err(|error| protocol(format!("response body was not UTF-8: {error}")))
    }

    fn ensure_success(&self, path: &str) -> Result<(), CdpError> {
        if (200..300).contains(&self.status) {
            return Ok(());
        }
        Err(CdpError::Http {
            status: self.status,
            path: path.to_string(),
            detail: self.reason.clone(),
        })
    }
}

/// Performs a blocking HTTP/1.1 `GET` against a loopback or remote endpoint.
///
/// # Errors
///
/// Returns [`CdpError::Io`] for connection or read failures and
/// [`CdpError::Protocol`] for malformed HTTP responses.
pub fn http_get(addr: &str, path: &str, timeout: Duration) -> Result<HttpResponse, CdpError> {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let authority = endpoint_authority(addr);
    let mut stream = connect_tcp(addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut response = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&buffer[..read]);
        if response.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(protocol(format!(
                "HTTP response exceeded {MAX_HTTP_RESPONSE_BYTES} bytes"
            )));
        }
        if http_response_complete(&response) {
            break;
        }
    }
    parse_http_response(&response)
}

fn http_response_complete(response: &[u8]) -> bool {
    let Some(header_end) = find_subslice(response, b"\r\n\r\n") else {
        return false;
    };
    let header_text = String::from_utf8_lossy(&response[..header_end]);
    let body = &response[header_end + 4..];
    for line in header_text.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                return decode_chunked(body).is_ok();
            }
            if name.trim().eq_ignore_ascii_case("content-length")
                && let Ok(length) = value.trim().parse::<usize>()
            {
                return body.len() >= length;
            }
        }
    }
    false
}

fn parse_http_response(response: &[u8]) -> Result<HttpResponse, CdpError> {
    let Some(header_end) = find_subslice(response, b"\r\n\r\n") else {
        return Err(protocol("HTTP response had no header terminator"));
    };
    let header_text = String::from_utf8_lossy(&response[..header_end]);
    let body = &response[header_end + 4..];
    let mut lines = header_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| protocol("HTTP response had no status line"))?;
    let mut status_parts = status_line.splitn(3, ' ');
    let version = status_parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(protocol(format!(
            "HTTP response had an invalid status line: {status_line}"
        )));
    }
    let status = status_parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| protocol(format!("HTTP response had no status code: {status_line}")))?;
    let reason = status_parts.next().unwrap_or_default().to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(protocol(format!("malformed HTTP header: {line}")));
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(body)?
    } else if let Some(length) = headers.get("content-length") {
        let length = length
            .parse::<usize>()
            .map_err(|error| protocol(format!("invalid Content-Length: {error}")))?;
        if body.len() < length {
            return Err(protocol(format!(
                "HTTP body truncated: expected {length} bytes, got {}",
                body.len()
            )));
        }
        body[..length].to_vec()
    } else {
        body.to_vec()
    };
    Ok(HttpResponse {
        status,
        reason,
        headers,
        body,
    })
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, CdpError> {
    let mut decoded = Vec::new();
    let mut rest = body;
    loop {
        let Some(line_end) = find_subslice(rest, b"\r\n") else {
            return Err(protocol("truncated chunk size line"));
        };
        let size_line = std::str::from_utf8(&rest[..line_end])
            .map_err(|error| protocol(format!("chunk size was not ASCII: {error}")))?;
        let size_text = size_line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|error| protocol(format!("invalid chunk size: {error}")))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size + 2 {
            return Err(protocol("truncated chunk payload"));
        }
        decoded.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    Ok(decoded)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn endpoint_authority(raw: &str) -> String {
    let trimmed = raw.trim();
    let (rest, default_port) = if let Some(s) = trimmed.strip_prefix("ws://") {
        (s, Some(80_u16))
    } else if let Some(s) = trimmed.strip_prefix("wss://") {
        (s, Some(443_u16))
    } else if let Some(s) = trimmed.strip_prefix("http://") {
        (s, Some(80_u16))
    } else if let Some(s) = trimmed.strip_prefix("https://") {
        (s, Some(443_u16))
    } else {
        (trimmed, None)
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let has_port = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .split_once(']')
            .is_some_and(|(_, tail)| tail.starts_with(':'))
    } else {
        authority.contains(':')
    };
    if !has_port && let Some(port) = default_port {
        format!("{authority}:{port}")
    } else {
        authority.to_string()
    }
}

fn connect_tcp(addr: &str, timeout: Duration) -> Result<TcpStream, CdpError> {
    let authority = endpoint_authority(addr);
    let mut last_error = None;
    for socket in authority.to_socket_addrs()? {
        match TcpStream::connect_timeout(&socket, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(CdpError::Io(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("{addr} did not resolve to a socket address"),
        )
    })))
}

/// Fetches `/json/version` from a `CDP` HTTP endpoint.
///
/// # Errors
///
/// Returns [`CdpError`] when the endpoint is unreachable, rejects the request,
/// or returns a malformed payload.
pub fn fetch_version(addr: &str, timeout: Duration) -> Result<BrowserVersion, CdpError> {
    let response = http_get(addr, "/json/version", timeout)?;
    response.ensure_success("/json/version")?;
    BrowserVersion::from_json(response.body_text()?)
}

/// Fetches `/json/list` from a `CDP` HTTP endpoint.
///
/// # Errors
///
/// Returns [`CdpError`] when the endpoint is unreachable, rejects the request,
/// or returns a malformed payload.
pub fn fetch_targets(addr: &str, timeout: Duration) -> Result<TargetInventory, CdpError> {
    let response = http_get(addr, "/json/list", timeout)?;
    response.ensure_success("/json/list")?;
    TargetInventory::from_json_list(response.body_text()?)
}

/// Fetches targets and best-effort version metadata.
///
/// A failed `/json/version` request is recorded in
/// [`TargetInventory::diagnostics`] instead of failing discovery.
///
/// # Errors
///
/// Returns [`CdpError`] when `/json/list` is unreachable or malformed.
pub fn discover_targets(addr: &str, timeout: Duration) -> Result<TargetInventory, CdpError> {
    let mut inventory = fetch_targets(addr, timeout)?;
    match fetch_version(addr, timeout) {
        Ok(version) => inventory.version = Some(version),
        Err(error) => inventory
            .diagnostics
            .push(format!("/json/version was unavailable: {error}")),
    }
    Ok(inventory)
}

// ---------------------------------------------------------------------------
// Availability probes and diagnostics
// ---------------------------------------------------------------------------

/// Result of looking up an executable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramProbe {
    /// Executable name or path that was probed.
    pub program: String,
    /// Resolved path, when found.
    pub path: Option<PathBuf>,
}

/// Result of probing an inspector endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EndpointProbe {
    /// No endpoint was supplied.
    NotProvided,
    /// The TCP connection succeeded.
    Reachable {
        /// Endpoint that was probed.
        address: String,
    },
    /// The TCP connection failed.
    Unreachable {
        /// Endpoint that was probed.
        address: String,
        /// Underlying error text.
        error: String,
    },
}

/// A structured reason why a capture cannot proceed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InspectorGap {
    /// Neither a program nor an endpoint was supplied.
    NoProbeInput,
    /// The runtime executable was not found.
    RuntimeUnavailable {
        /// Detected runtime.
        runtime: JsWasmRuntimeKind,
        /// Executable that was searched for.
        program: String,
    },
    /// The endpoint did not accept a TCP connection.
    EndpointUnreachable {
        /// Endpoint that was probed.
        address: String,
        /// Underlying error text.
        error: String,
    },
    /// Discovery returned an unexpected HTTP status.
    HttpStatus {
        /// Endpoint that was probed.
        address: String,
        /// Requested path.
        path: String,
        /// HTTP status.
        status: u16,
    },
    /// Discovery returned a body that could not be parsed.
    MalformedResponse {
        /// Endpoint that was probed.
        address: String,
        /// Parsing detail.
        detail: String,
    },
    /// Discovery found no target that accepts an attach.
    NoAttachableTargets {
        /// Endpoint that was probed.
        address: String,
    },
    /// The inspector refused a command.
    InspectorRefused {
        /// Protocol error detail.
        detail: String,
    },
    /// A target was missing its `webSocketDebuggerUrl`.
    MissingWebSocketUrl {
        /// Target identifier.
        target_id: String,
    },
}

impl InspectorGap {
    /// Human-readable diagnostic line.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::NoProbeInput => {
                "no runtime executable or inspector endpoint was provided".to_string()
            }
            Self::RuntimeUnavailable { runtime, program } => format!(
                "{} is not installed or not on PATH ({program})",
                runtime.as_str()
            ),
            Self::EndpointUnreachable { address, error } => {
                format!("inspector endpoint {address} is unreachable: {error}")
            }
            Self::HttpStatus {
                address,
                path,
                status,
            } => format!("inspector endpoint {address} returned HTTP {status} for {path}"),
            Self::MalformedResponse { address, detail } => {
                format!("inspector endpoint {address} returned an unusable response: {detail}")
            }
            Self::NoAttachableTargets { address } => format!(
                "inspector endpoint {address} exposed no target with a webSocketDebuggerUrl"
            ),
            Self::InspectorRefused { detail } => {
                format!("inspector refused the capture command: {detail}")
            }
            Self::MissingWebSocketUrl { target_id } => {
                format!("target {target_id} did not expose a webSocketDebuggerUrl")
            }
        }
    }
}

/// Structured availability report for a runtime and endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InspectorProbe {
    /// Runtime that was probed.
    pub runtime: JsWasmRuntimeKind,
    /// Executable probe, when a program was supplied.
    pub program: Option<ProgramProbe>,
    /// Endpoint probe.
    pub endpoint: EndpointProbe,
    /// Targets discovered over HTTP, when the endpoint answered.
    pub targets: Option<TargetInventory>,
    /// Reasons the capture cannot proceed.
    pub gaps: Vec<InspectorGap>,
}

impl InspectorProbe {
    /// Whether no gaps were found.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.gaps.is_empty()
    }

    /// Renders every gap as a diagnostic line.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<String> {
        self.gaps.iter().map(InspectorGap::message).collect()
    }
}

/// Finds an executable on `PATH`.
#[must_use]
pub fn find_program(program: &str) -> Option<PathBuf> {
    find_program_in_path(program, std::env::var_os("PATH").as_deref())
}

/// Finds an executable in an explicit `PATH` value.
#[must_use]
pub fn find_program_in_path(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let candidate = Path::new(program);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    std::env::split_paths(path?)
        .map(|directory| directory.join(program))
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Probes a runtime executable, endpoint, and target list.
///
/// When `endpoint` is an HTTP `CDP` address, discovery is attempted and its
/// failures are recorded as [`InspectorGap`] values. `WebSocket` endpoints are
/// only checked for TCP reachability.
#[must_use]
pub fn probe_runtime(
    runtime: JsWasmRuntimeKind,
    program: Option<&str>,
    endpoint: Option<&str>,
    timeout: Duration,
) -> InspectorProbe {
    let mut gaps = Vec::new();
    let program_probe = program.map(|program| {
        let path = find_program(program);
        if path.is_none() {
            gaps.push(InspectorGap::RuntimeUnavailable {
                runtime,
                program: program.to_string(),
            });
        }
        ProgramProbe {
            program: program.to_string(),
            path,
        }
    });

    let (endpoint_probe, targets) = match endpoint {
        Some(address) => match connect_tcp(address, timeout) {
            Ok(stream) => {
                // Drop the probe connection before HTTP discovery so a
                // single-threaded test server is not stuck waiting on it.
                drop(stream);
                let probe = EndpointProbe::Reachable {
                    address: address.to_string(),
                };
                if address.starts_with("ws://") || address.starts_with("wss://") {
                    (probe, None)
                } else {
                    match discover_targets(address, timeout) {
                        Ok(inventory) => {
                            if inventory.attachable(true).is_empty() {
                                gaps.push(InspectorGap::NoAttachableTargets {
                                    address: address.to_string(),
                                });
                            }
                            (probe, Some(inventory))
                        }
                        Err(error) => {
                            gaps.push(gap_from_error(address, &error));
                            (probe, None)
                        }
                    }
                }
            }
            Err(error) => {
                gaps.push(InspectorGap::EndpointUnreachable {
                    address: address.to_string(),
                    error: error.to_string(),
                });
                (
                    EndpointProbe::Unreachable {
                        address: address.to_string(),
                        error: error.to_string(),
                    },
                    None,
                )
            }
        },
        None => (EndpointProbe::NotProvided, None),
    };

    if program.is_none() && endpoint.is_none() {
        gaps.push(InspectorGap::NoProbeInput);
    }

    InspectorProbe {
        runtime,
        program: program_probe,
        endpoint: endpoint_probe,
        targets,
        gaps,
    }
}

fn gap_from_error(address: &str, error: &CdpError) -> InspectorGap {
    match error {
        CdpError::Http { status, path, .. } => InspectorGap::HttpStatus {
            address: address.to_string(),
            path: path.clone(),
            status: *status,
        },
        CdpError::Io(_) | CdpError::Unavailable(_) | CdpError::Protocol(_) | CdpError::Json(_) => {
            InspectorGap::MalformedResponse {
                address: address.to_string(),
                detail: error.to_string(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WebSocket framing (RFC 6455)
// ---------------------------------------------------------------------------

/// `WebSocket` frame opcode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WsOpcode {
    /// Continuation of a fragmented message.
    Continuation,
    /// UTF-8 text message.
    Text,
    /// Binary message.
    Binary,
    /// Connection close.
    Close,
    /// Ping.
    Ping,
    /// Pong.
    Pong,
}

impl WsOpcode {
    /// Decodes the low nibble of the first frame byte.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x0 => Some(Self::Continuation),
            0x1 => Some(Self::Text),
            0x2 => Some(Self::Binary),
            0x8 => Some(Self::Close),
            0x9 => Some(Self::Ping),
            0xA => Some(Self::Pong),
            _ => None,
        }
    }

    /// Encodes the opcode nibble.
    #[must_use]
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Continuation => 0x0,
            Self::Text => 0x1,
            Self::Binary => 0x2,
            Self::Close => 0x8,
            Self::Ping => 0x9,
            Self::Pong => 0xA,
        }
    }

    /// Whether this is a control opcode.
    #[must_use]
    pub const fn is_control(self) -> bool {
        self.as_byte() & 0x8 != 0
    }
}

/// One `WebSocket` frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WsFrame {
    /// Final fragment flag.
    pub fin: bool,
    /// Frame opcode.
    pub opcode: WsOpcode,
    /// Unmasked payload.
    pub payload: Vec<u8>,
}

impl WsFrame {
    /// Builds a final text frame.
    #[must_use]
    pub fn text(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            fin: true,
            opcode: WsOpcode::Text,
            payload: payload.into(),
        }
    }

    /// Builds a final binary frame.
    #[must_use]
    pub fn binary(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            fin: true,
            opcode: WsOpcode::Binary,
            payload: payload.into(),
        }
    }

    /// Builds a ping frame.
    #[must_use]
    pub fn ping(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            fin: true,
            opcode: WsOpcode::Ping,
            payload: payload.into(),
        }
    }

    /// Builds a pong frame.
    #[must_use]
    pub fn pong(payload: impl Into<Vec<u8>>) -> Self {
        Self {
            fin: true,
            opcode: WsOpcode::Pong,
            payload: payload.into(),
        }
    }

    /// Builds a close frame with an optional status code.
    #[must_use]
    pub fn close(code: Option<u16>, reason: &str) -> Self {
        let mut payload = Vec::new();
        if let Some(code) = code {
            payload.extend_from_slice(&code.to_be_bytes());
            payload.extend_from_slice(reason.as_bytes());
        }
        Self {
            fin: true,
            opcode: WsOpcode::Close,
            payload,
        }
    }

    /// Encodes the frame, masking the payload when `mask` is true.
    ///
    /// Client-to-server frames must be masked; server-to-client frames must
    /// not be.
    #[must_use]
    pub fn encode(&self, mask: bool) -> Vec<u8> {
        if mask {
            self.encode_with_mask_key(fresh_mask_key())
        } else {
            self.encode_inner(None)
        }
    }

    /// Encodes a masked frame with an explicit key, which keeps tests
    /// deterministic.
    #[must_use]
    pub fn encode_with_mask_key(&self, key: [u8; 4]) -> Vec<u8> {
        self.encode_inner(Some(key))
    }

    fn encode_inner(&self, mask: Option<[u8; 4]>) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.payload.len() + 14);
        out.push((if self.fin { 0x80 } else { 0 }) | self.opcode.as_byte());
        let mask_bit = if mask.is_some() { 0x80 } else { 0 };
        encode_payload_length(&mut out, mask_bit, self.payload.len());
        match mask {
            Some(key) => {
                out.extend_from_slice(&key);
                for (index, byte) in self.payload.iter().enumerate() {
                    out.push(byte ^ key[index % 4]);
                }
            }
            None => out.extend_from_slice(&self.payload),
        }
        out
    }

    /// Decodes one frame from the front of `buffer`.
    ///
    /// Returns `Ok(None)` when the frame is incomplete, so callers can read
    /// more bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] for reserved bits, unknown opcodes,
    /// oversized control frames, or payloads beyond [`MAX_WS_PAYLOAD_BYTES`].
    pub fn decode(buffer: &[u8]) -> Result<Option<(Self, usize)>, CdpError> {
        if buffer.len() < 2 {
            return Ok(None);
        }
        let first = buffer[0];
        let second = buffer[1];
        if first & 0x70 != 0 {
            return Err(protocol("WebSocket reserved bits were set"));
        }
        let opcode = WsOpcode::from_byte(first & 0x0F)
            .ok_or_else(|| protocol(format!("unknown WebSocket opcode {}", first & 0x0F)))?;
        let fin = first & 0x80 != 0;
        let masked = second & 0x80 != 0;
        let length_marker = second & 0x7F;
        let mut offset = 2_usize;
        let payload_len = match length_marker {
            0..=125 => usize::from(length_marker),
            126 => {
                if buffer.len() < offset + 2 {
                    return Ok(None);
                }
                let length = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]);
                offset += 2;
                usize::from(length)
            }
            _ => {
                if buffer.len() < offset + 8 {
                    return Ok(None);
                }
                let mut bytes = [0_u8; 8];
                bytes.copy_from_slice(&buffer[offset..offset + 8]);
                offset += 8;
                let length = u64::from_be_bytes(bytes);
                if length & (1 << 63) != 0 {
                    return Err(protocol("WebSocket payload length had the high bit set"));
                }
                usize::try_from(length)
                    .map_err(|_| protocol("WebSocket payload length exceeds usize"))?
            }
        };
        if payload_len > MAX_WS_PAYLOAD_BYTES {
            return Err(protocol(format!(
                "WebSocket payload of {payload_len} bytes exceeds {MAX_WS_PAYLOAD_BYTES}"
            )));
        }
        if opcode.is_control() {
            if !fin {
                return Err(protocol("fragmented control frame"));
            }
            if payload_len > 125 {
                return Err(protocol("control frame payload exceeds 125 bytes"));
            }
        }
        let mask_key = if masked {
            if buffer.len() < offset + 4 {
                return Ok(None);
            }
            let key = [
                buffer[offset],
                buffer[offset + 1],
                buffer[offset + 2],
                buffer[offset + 3],
            ];
            offset += 4;
            Some(key)
        } else {
            None
        };
        let total = offset
            .checked_add(payload_len)
            .ok_or_else(|| protocol("WebSocket frame length overflowed"))?;
        if buffer.len() < total {
            return Ok(None);
        }
        let mut payload = buffer[offset..total].to_vec();
        if let Some(key) = mask_key {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= key[index % 4];
            }
        }
        Ok(Some((
            Self {
                fin,
                opcode,
                payload,
            },
            total,
        )))
    }

    /// Decodes every complete frame in `buffer`.
    ///
    /// Returns the frames and the number of bytes they consumed. A trailing
    /// incomplete frame is left for the caller.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when a complete frame is malformed.
    pub fn decode_all(buffer: &[u8]) -> Result<(Vec<Self>, usize), CdpError> {
        let mut frames = Vec::new();
        let mut consumed = 0_usize;
        while let Some((frame, used)) = Self::decode(&buffer[consumed..])? {
            consumed += used;
            frames.push(frame);
        }
        Ok((frames, consumed))
    }

    /// Interprets the payload as a UTF-8 text message.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the frame is not text or the
    /// payload is not UTF-8.
    pub fn text_payload(&self) -> Result<&str, CdpError> {
        if self.opcode != WsOpcode::Text {
            return Err(protocol(format!(
                "expected a text frame, got {:?}",
                self.opcode
            )));
        }
        std::str::from_utf8(&self.payload)
            .map_err(|error| protocol(format!("text frame was not UTF-8: {error}")))
    }
}

fn encode_payload_length(out: &mut Vec<u8>, mask_bit: u8, length: usize) {
    if length < 126 {
        out.push(mask_bit | u8::try_from(length).unwrap_or(125));
    } else if let Ok(length) = u16::try_from(length) {
        out.push(mask_bit | 0x7e);
        out.extend_from_slice(&length.to_be_bytes());
    } else {
        out.push(mask_bit | 0x7f);
        out.extend_from_slice(&u64::try_from(length).unwrap_or(u64::MAX).to_be_bytes());
    }
}

fn fresh_mask_key() -> [u8; 4] {
    static COUNTER: AtomicU32 = AtomicU32::new(1);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.subsec_nanos());
    let mixed = sequence
        .wrapping_mul(0x9E37_79B9)
        .wrapping_add(nanos)
        .wrapping_add(std::process::id().rotate_left(13));
    mixed.to_le_bytes()
}

/// Reassembles fragmented `WebSocket` messages.
#[derive(Clone, Debug, Default)]
pub struct WsMessageAssembler {
    fragments: Vec<u8>,
    opcode: Option<WsOpcode>,
}

impl WsMessageAssembler {
    /// Creates an empty assembler.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one frame.
    ///
    /// Control frames are returned immediately. Data frames return a complete
    /// message once the final fragment arrives.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] for an unexpected continuation or a new
    /// data frame while a fragmented message is still open.
    pub fn push(&mut self, frame: WsFrame) -> Result<Option<WsFrame>, CdpError> {
        if frame.opcode.is_control() {
            return Ok(Some(frame));
        }
        match frame.opcode {
            WsOpcode::Continuation => {
                if self.opcode.is_none() {
                    return Err(protocol("continuation frame without a started message"));
                }
                self.fragments.extend_from_slice(&frame.payload);
                if frame.fin {
                    let opcode = self.opcode.take().unwrap_or(WsOpcode::Binary);
                    let payload = std::mem::take(&mut self.fragments);
                    return Ok(Some(WsFrame {
                        fin: true,
                        opcode,
                        payload,
                    }));
                }
            }
            WsOpcode::Text | WsOpcode::Binary => {
                if self.opcode.is_some() {
                    return Err(protocol(
                        "new data frame arrived before the fragmented message finished",
                    ));
                }
                if frame.fin {
                    return Ok(Some(frame));
                }
                self.opcode = Some(frame.opcode);
                self.fragments.extend_from_slice(&frame.payload);
            }
            WsOpcode::Close | WsOpcode::Ping | WsOpcode::Pong => {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }
}

/// Builds a `WebSocket` upgrade request.
#[must_use]
pub fn ws_handshake_request(host: &str, path: &str, sec_websocket_key: &str) -> String {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {sec_websocket_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
}

/// Validates the essential fields of a `WebSocket` upgrade response.
///
/// The `Sec-WebSocket-Accept` digest is not recomputed here; callers that need
/// full RFC validation can compare it themselves.
///
/// # Errors
///
/// Returns [`CdpError::Protocol`] when the response is not a `101` upgrade.
pub fn parse_ws_handshake_response(response: &str) -> Result<(), CdpError> {
    let mut lines = response.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| protocol("WebSocket handshake response was empty"))?;
    if !status_line.contains(" 101 ") {
        return Err(protocol(format!(
            "WebSocket upgrade was not accepted: {status_line}"
        )));
    }
    let mut upgrade = false;
    let mut connection = false;
    let mut accept = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "upgrade" => upgrade = value.eq_ignore_ascii_case("websocket"),
            "connection" => {
                connection = value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
            }
            "sec-websocket-accept" => accept = !value.is_empty(),
            _ => {}
        }
    }
    if !upgrade || !connection || !accept {
        return Err(protocol(
            "WebSocket handshake response was missing Upgrade, Connection, or Sec-WebSocket-Accept",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// CDP / Inspector JSON-RPC
// ---------------------------------------------------------------------------

/// A protocol request with a correlated identifier.
#[derive(Clone, Debug, PartialEq)]
pub struct CdpRequest {
    /// Request identifier.
    pub id: u64,
    /// Protocol method such as `Profiler.start`.
    pub method: String,
    /// Optional method parameters.
    pub params: Option<Value>,
}

impl CdpRequest {
    /// Builds a request without parameters.
    #[must_use]
    pub fn new(id: u64, method: impl Into<String>) -> Self {
        Self {
            id,
            method: method.into(),
            params: None,
        }
    }

    /// Adds or replaces parameters.
    #[must_use]
    pub fn with_params(mut self, params: Value) -> Self {
        self.params = Some(params);
        self
    }

    /// Serializes the request as JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut value = json!({ "id": self.id, "method": self.method });
        if let Some(params) = &self.params {
            value["params"] = params.clone();
        }
        value.to_string()
    }

    /// Wraps the request in a text frame.
    #[must_use]
    pub fn to_frame(&self) -> WsFrame {
        WsFrame::text(self.to_json())
    }
}

/// Protocol error returned in a response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CdpErrorObject {
    /// Numeric protocol error code.
    pub code: i64,
    /// Error message.
    pub message: String,
    /// Optional structured detail rendered as a string.
    pub data: Option<String>,
}

impl CdpErrorObject {
    /// Parses an error object.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the value is not an object.
    pub fn from_value(value: &Value) -> Result<Self, CdpError> {
        if !value.is_object() {
            return Err(protocol("CDP error was not an object"));
        }
        Ok(Self {
            code: value.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown protocol error")
                .to_string(),
            data: value.get("data").map(|data| {
                data.as_str()
                    .map_or_else(|| data.to_string(), str::to_string)
            }),
        })
    }

    /// Human-readable error.
    #[must_use]
    pub fn display_message(&self) -> String {
        match &self.data {
            Some(data) => format!("CDP error {}: {} ({data})", self.code, self.message),
            None => format!("CDP error {}: {}", self.code, self.message),
        }
    }
}

/// A response to a [`CdpRequest`].
#[derive(Clone, Debug, PartialEq)]
pub struct CdpResponse {
    /// Correlated request identifier.
    pub id: u64,
    /// Successful result payload.
    pub result: Option<Value>,
    /// Protocol error payload.
    pub error: Option<CdpErrorObject>,
}

impl CdpResponse {
    /// Returns the result or converts the protocol error into [`CdpError`].
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the response carried an error.
    pub fn into_result(self) -> Result<Value, CdpError> {
        if let Some(error) = self.error {
            return Err(protocol(error.display_message()));
        }
        Ok(self.result.unwrap_or(Value::Null))
    }
}

/// An asynchronous protocol event.
#[derive(Clone, Debug, PartialEq)]
pub struct CdpEvent {
    /// Event method such as `Tracing.dataCollected`.
    pub method: String,
    /// Optional event parameters.
    pub params: Option<Value>,
}

/// A decoded `CDP`/`Inspector` message.
#[derive(Clone, Debug, PartialEq)]
pub enum CdpMessage {
    /// Response to a request.
    Response(CdpResponse),
    /// Asynchronous event.
    Event(CdpEvent),
}

impl CdpMessage {
    /// Parses a text message.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Json`] for invalid JSON and
    /// [`CdpError::Protocol`] when the message is neither a response nor an
    /// event.
    pub fn parse(text: &str) -> Result<Self, CdpError> {
        let value: Value = serde_json::from_str(text)?;
        Self::from_value(&value)
    }

    /// Parses a JSON value.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the message is neither a response
    /// nor an event.
    pub fn from_value(value: &Value) -> Result<Self, CdpError> {
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            let error = value
                .get("error")
                .map(CdpErrorObject::from_value)
                .transpose()?;
            return Ok(Self::Response(CdpResponse {
                id,
                result: value.get("result").cloned(),
                error,
            }));
        }
        if let Some(method) = value.get("method").and_then(Value::as_str) {
            return Ok(Self::Event(CdpEvent {
                method: method.to_string(),
                params: value.get("params").cloned(),
            }));
        }
        Err(protocol(
            "CDP message had neither an id nor a method: expected a response or event",
        ))
    }
}

/// Correlates requests with their responses.
#[derive(Clone, Debug)]
pub struct CdpCorrelator {
    next_id: u64,
    pending: BTreeMap<u64, String>,
}

impl Default for CdpCorrelator {
    fn default() -> Self {
        Self {
            next_id: 1,
            pending: BTreeMap::new(),
        }
    }
}

impl CdpCorrelator {
    /// Creates a correlator whose first request id is `1`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues a command and records its method for later correlation.
    pub fn issue(&mut self, command: &CdpCommand) -> CdpRequest {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.pending.insert(id, command.method.clone());
        command.request(id)
    }

    /// Resolves a response against the pending request table.
    #[must_use]
    pub fn resolve(&mut self, message: &CdpMessage) -> Option<CdpResolved> {
        let CdpMessage::Response(response) = message else {
            return None;
        };
        let method = self.pending.remove(&response.id)?;
        Some(CdpResolved {
            method,
            response: response.clone(),
        })
    }

    /// Number of requests awaiting a response.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// A response paired with the method that produced it.
#[derive(Clone, Debug, PartialEq)]
pub struct CdpResolved {
    /// Method of the original request.
    pub method: String,
    /// Correlated response.
    pub response: CdpResponse,
}

/// A protocol command independent of its request identifier.
#[derive(Clone, Debug, PartialEq)]
pub struct CdpCommand {
    /// Method name.
    pub method: String,
    /// Optional parameters.
    pub params: Option<Value>,
}

impl CdpCommand {
    /// Builds a command without parameters.
    #[must_use]
    pub fn new(method: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            params: None,
        }
    }

    /// Adds parameters.
    #[must_use]
    pub fn with_params(mut self, params: Value) -> Self {
        self.params = Some(params);
        self
    }

    /// Materializes a request with `id`.
    #[must_use]
    pub fn request(&self, id: u64) -> CdpRequest {
        CdpRequest {
            id,
            method: self.method.clone(),
            params: self.params.clone(),
        }
    }

    /// `Profiler.enable`.
    #[must_use]
    pub fn profiler_enable() -> Self {
        Self::new("Profiler.enable")
    }

    /// `Profiler.start`.
    #[must_use]
    pub fn profiler_start() -> Self {
        Self::new("Profiler.start")
    }

    /// `Profiler.stop`.
    #[must_use]
    pub fn profiler_stop() -> Self {
        Self::new("Profiler.stop")
    }

    /// `HeapProfiler.enable`.
    #[must_use]
    pub fn heap_profiler_enable() -> Self {
        Self::new("HeapProfiler.enable")
    }

    /// `HeapProfiler.startSampling`.
    #[must_use]
    pub fn heap_profiler_start_sampling(sampling_interval_bytes: Option<u64>) -> Self {
        let command = Self::new("HeapProfiler.startSampling");
        match sampling_interval_bytes {
            Some(interval) => command.with_params(json!({ "samplingInterval": interval })),
            None => command,
        }
    }

    /// `HeapProfiler.stopSampling`.
    #[must_use]
    pub fn heap_profiler_stop_sampling() -> Self {
        Self::new("HeapProfiler.stopSampling")
    }

    /// `Runtime.enable`.
    #[must_use]
    pub fn runtime_enable() -> Self {
        Self::new("Runtime.enable")
    }

    /// `Target.setAutoAttach`.
    #[must_use]
    pub fn target_set_auto_attach(config: AutoAttachConfig) -> Self {
        Self::new("Target.setAutoAttach").with_params(json!({
            "autoAttach": config.auto_attach,
            "waitForDebuggerOnStart": config.wait_for_debugger,
            "flatten": config.flatten,
        }))
    }

    /// `Tracing.start`.
    #[must_use]
    pub fn tracing_start(config: &TracingConfig) -> Self {
        Self::new("Tracing.start").with_params(config.to_params())
    }

    /// `Tracing.end`.
    #[must_use]
    pub fn tracing_end() -> Self {
        Self::new("Tracing.end")
    }
}

/// Options for `Target.setAutoAttach`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AutoAttachConfig {
    /// Attach to new targets automatically.
    pub auto_attach: bool,
    /// Pause new targets until a debugger continues them.
    pub wait_for_debugger: bool,
    /// Use the flat session model.
    pub flatten: bool,
}

impl Default for AutoAttachConfig {
    fn default() -> Self {
        Self {
            auto_attach: true,
            wait_for_debugger: false,
            flatten: true,
        }
    }
}

/// How tracing events are transferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TracingTransferMode {
    /// Emit `Tracing.dataCollected` events.
    ReportEvents,
    /// Return a stream handle that is read with `IO.read`.
    ReturnAsStream,
}

impl TracingTransferMode {
    /// Protocol string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReportEvents => "ReportEvents",
            Self::ReturnAsStream => "ReturnAsStream",
        }
    }
}

/// `Tracing.start` configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TracingConfig {
    /// Categories to include.
    pub categories: Vec<String>,
    /// Categories to exclude.
    pub excluded_categories: Vec<String>,
    /// Event transfer mode.
    pub transfer_mode: TracingTransferMode,
    /// Optional trace buffer size in KiB.
    pub trace_buffer_size_kib: Option<u32>,
}

impl Default for TracingConfig {
    fn default() -> Self {
        Self {
            categories: Vec::new(),
            excluded_categories: Vec::new(),
            transfer_mode: TracingTransferMode::ReportEvents,
            trace_buffer_size_kib: None,
        }
    }
}

impl TracingConfig {
    /// Renders the `Tracing.start` parameters.
    #[must_use]
    pub fn to_params(&self) -> Value {
        let mut trace_config = json!({
            "includedCategories": self.categories,
            "excludedCategories": self.excluded_categories,
        });
        if let Some(size) = self.trace_buffer_size_kib {
            trace_config["traceBufferSizeInKb"] = json!(size);
        }
        json!({
            "traceConfig": trace_config,
            "transferMode": self.transfer_mode.as_str(),
        })
    }
}

// ---------------------------------------------------------------------------
// Profile payload parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
struct CallFrame {
    function_name: String,
    url: String,
    line_number: i64,
    column_number: i64,
}

fn parse_call_frame(value: Option<&Value>) -> CallFrame {
    let value = value.unwrap_or(&Value::Null);
    CallFrame {
        function_name: value
            .get("functionName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        url: value
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        line_number: value
            .get("lineNumber")
            .and_then(Value::as_i64)
            .unwrap_or(-1),
        column_number: value
            .get("columnNumber")
            .and_then(Value::as_i64)
            .unwrap_or(-1),
    }
}

fn is_wasm_frame(function_name: &str, url: &str) -> bool {
    url.starts_with("wasm://")
        || url.contains(".wasm")
        || function_name.starts_with("wasm-function")
}

/// One aggregated CPU profile entry.
#[derive(Clone, Debug, PartialEq)]
pub struct CpuFunctionHit {
    /// Function name, possibly a `WASM` function index.
    pub function_name: String,
    /// Script URL.
    pub url: String,
    /// Source line.
    pub line_number: i64,
    /// Source column.
    pub column_number: i64,
    /// Number of samples attributed to this function.
    pub hit_count: usize,
    /// Whether the frame came from `WASM`.
    pub is_wasm: bool,
}

/// Summary of a `Profiler.stop` CPU profile.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuProfileSummary {
    /// Number of profile nodes.
    pub node_count: usize,
    /// Number of samples.
    pub sample_count: usize,
    /// Profile start in microseconds.
    pub start_time_us: f64,
    /// Profile end in microseconds.
    pub end_time_us: f64,
    /// End minus start in microseconds.
    pub duration_us: f64,
    /// Total samples attributed to functions.
    pub total_hits: usize,
    /// Functions sorted by descending hit count.
    pub functions: Vec<CpuFunctionHit>,
}

impl CpuProfileSummary {
    /// Parses a `Profiler.stop` result.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the result lacks a profile.
    pub fn from_profiler_stop(value: &Value) -> Result<Self, CdpError> {
        let profile = value
            .get("profile")
            .ok_or_else(|| protocol("Profiler.stop result did not contain a profile"))?;
        Self::from_profile(profile)
    }

    /// Parses a raw V8 CPU profile object.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when nodes are missing or malformed.
    pub fn from_profile(profile: &Value) -> Result<Self, CdpError> {
        let nodes = profile
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| protocol("CPU profile did not contain a nodes array"))?;
        let mut by_id: BTreeMap<u64, CpuFunctionHit> = BTreeMap::new();
        for node in nodes {
            let id = node
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| protocol("CPU profile node did not have a numeric id"))?;
            let frame = parse_call_frame(node.get("callFrame"));
            let hit_count = node
                .get("hitCount")
                .and_then(Value::as_u64)
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(0);
            let is_wasm = is_wasm_frame(&frame.function_name, &frame.url);
            by_id.insert(
                id,
                CpuFunctionHit {
                    function_name: frame.function_name,
                    url: frame.url,
                    line_number: frame.line_number,
                    column_number: frame.column_number,
                    hit_count,
                    is_wasm,
                },
            );
        }

        let samples = profile.get("samples").and_then(Value::as_array);
        if let Some(samples) = samples {
            let mut counts: BTreeMap<u64, usize> = BTreeMap::new();
            for sample in samples {
                if let Some(id) = sample.as_u64() {
                    *counts.entry(id).or_default() += 1;
                }
            }
            for (id, hit) in &mut by_id {
                hit.hit_count = counts.get(id).copied().unwrap_or(0);
            }
        }

        let functions: Vec<CpuFunctionHit> = {
            let mut functions: Vec<CpuFunctionHit> = by_id.into_values().collect();
            functions.sort_by(|left, right| {
                right
                    .hit_count
                    .cmp(&left.hit_count)
                    .then_with(|| left.function_name.cmp(&right.function_name))
                    .then_with(|| left.url.cmp(&right.url))
            });
            functions
        };
        let total_hits = functions.iter().map(|hit| hit.hit_count).sum();
        let start_time_us = profile
            .get("startTime")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let end_time_us = profile
            .get("endTime")
            .and_then(Value::as_f64)
            .unwrap_or(start_time_us);

        Ok(Self {
            node_count: nodes.len(),
            sample_count: samples.map_or(0, Vec::len),
            start_time_us,
            end_time_us,
            duration_us: (end_time_us - start_time_us).max(0.0),
            total_hits,
            functions,
        })
    }

    /// First `limit` functions.
    #[must_use]
    pub fn top_functions(&self, limit: usize) -> &[CpuFunctionHit] {
        &self.functions[..limit.min(self.functions.len())]
    }

    /// Samples attributed to `WASM` frames.
    #[must_use]
    pub fn wasm_hit_count(&self) -> usize {
        self.functions
            .iter()
            .filter(|hit| hit.is_wasm)
            .map(|hit| hit.hit_count)
            .sum()
    }
}

/// One aggregated allocation sampling entry.
#[derive(Clone, Debug, PartialEq)]
pub struct AllocationFrameSummary {
    /// Function name.
    pub function_name: String,
    /// Script URL.
    pub url: String,
    /// Source line.
    pub line_number: i64,
    /// Source column.
    pub column_number: i64,
    /// Bytes sampled at this frame.
    pub self_bytes: u64,
    /// Number of nodes merged into this frame.
    pub node_count: usize,
    /// Whether the frame came from `WASM`.
    pub is_wasm: bool,
}

/// Summary of a `HeapProfiler.stopSampling` result.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AllocationSampleSummary {
    /// Total sampled bytes.
    pub total_bytes: u64,
    /// Number of heap profile nodes.
    pub node_count: usize,
    /// Sampled bytes attributed to `WASM` frames.
    pub wasm_bytes: u64,
    /// Frames sorted by descending sampled bytes.
    pub frames: Vec<AllocationFrameSummary>,
}

impl AllocationSampleSummary {
    /// Parses a `HeapProfiler.stopSampling` result.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the result lacks a profile.
    pub fn from_stop_sampling(value: &Value) -> Result<Self, CdpError> {
        let profile = value.get("profile").ok_or_else(|| {
            protocol("HeapProfiler.stopSampling result did not contain a profile")
        })?;
        Self::from_profile(profile)
    }

    /// Parses a raw sampling heap profile.
    ///
    /// # Errors
    ///
    /// Returns [`CdpError::Protocol`] when the profile lacks a `head` node.
    pub fn from_profile(profile: &Value) -> Result<Self, CdpError> {
        let head = profile
            .get("head")
            .ok_or_else(|| protocol("sampling heap profile did not contain a head node"))?;
        let mut stack = vec![head];
        let mut totals: BTreeMap<(String, String, i64, i64), (u64, usize)> = BTreeMap::new();
        let mut node_count = 0_usize;
        let mut total_bytes = 0_u64;
        let mut wasm_bytes = 0_u64;
        while let Some(node) = stack.pop() {
            node_count += 1;
            let self_size = node.get("selfSize").and_then(Value::as_u64).unwrap_or(0);
            total_bytes = total_bytes.saturating_add(self_size);
            let frame = parse_call_frame(node.get("callFrame"));
            let is_wasm = is_wasm_frame(&frame.function_name, &frame.url);
            if is_wasm {
                wasm_bytes = wasm_bytes.saturating_add(self_size);
            }
            let entry = totals
                .entry((
                    frame.function_name,
                    frame.url,
                    frame.line_number,
                    frame.column_number,
                ))
                .or_insert((0, 0));
            entry.0 = entry.0.saturating_add(self_size);
            entry.1 += 1;
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                stack.extend(children);
            }
        }
        let mut frames: Vec<AllocationFrameSummary> = totals
            .into_iter()
            .map(
                |((function_name, url, line_number, column_number), (self_bytes, node_count))| {
                    let is_wasm = is_wasm_frame(&function_name, &url);
                    AllocationFrameSummary {
                        function_name,
                        url,
                        line_number,
                        column_number,
                        self_bytes,
                        node_count,
                        is_wasm,
                    }
                },
            )
            .collect();
        frames.sort_by(|left, right| {
            right
                .self_bytes
                .cmp(&left.self_bytes)
                .then_with(|| left.function_name.cmp(&right.function_name))
                .then_with(|| left.url.cmp(&right.url))
        });
        Ok(Self {
            total_bytes,
            node_count,
            wasm_bytes,
            frames,
        })
    }

    /// Frames attributed to `WASM`.
    #[must_use]
    pub fn wasm_frames(&self) -> Vec<&AllocationFrameSummary> {
        self.frames.iter().filter(|frame| frame.is_wasm).collect()
    }
}
