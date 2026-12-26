use crate::backends::offcpu::OffcpuMethod;
use crate::backends::{BackendResult, ProfileRequest, async_collectors};
use crate::cli::{
    AsyncBackendChoice, DEFAULT_PROFILE_DURATION_SECS, DEFAULT_SAMPLE_FREQUENCY, OffcpuChoice,
    PerfCallGraph, PerfEvent, ProfileInvocation, ProfileKind, SymbolizerKind,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DurationSupport {
    Always,
    AttachOnly,
    CommandWithLimit,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationMode {
    Direct,
    CargoPreBuild { attach_only: bool },
}

/// Static capability contract for a `(platform, backend)` profiling route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct BackendCapabilities {
    pub platform: &'static str,
    pub kind: ProfileKind,
    pub backend: &'static str,
    pub supports_pid: bool,
    pub supports_threads: bool,
    pub supports_frequency: bool,
    pub supports_event: bool,
    pub supports_call_graph: bool,
    pub supports_no_symbols: bool,
    pub supports_symbols_override: bool,
    pub supports_symbolizer: bool,
    pub duration: DurationSupport,
    pub supports_offcpu_method: bool,
    pub unsupported_remedy: &'static str,
}

pub const LINUX_PERF_CAPABILITIES: BackendCapabilities = BackendCapabilities {
    platform: "linux",
    kind: ProfileKind::Cpu,
    backend: "linux_perf",
    supports_pid: true,
    supports_threads: true,
    supports_frequency: true,
    supports_event: true,
    supports_call_graph: true,
    supports_no_symbols: true,
    supports_symbols_override: true,
    supports_symbolizer: true,
    duration: DurationSupport::AttachOnly,
    supports_offcpu_method: false,
    unsupported_remedy: "remove the flag; --duration-secs applies only to attach targets",
};

pub const HEAPTRACK_CAPABILITIES: BackendCapabilities = BackendCapabilities {
    platform: "linux",
    kind: ProfileKind::Memory,
    backend: "heaptrack",
    supports_pid: true,
    supports_threads: false,
    supports_frequency: false,
    supports_event: false,
    supports_call_graph: false,
    supports_no_symbols: true,
    supports_symbols_override: false,
    supports_symbolizer: false,
    duration: DurationSupport::AttachOnly,
    supports_offcpu_method: false,
    unsupported_remedy: "remove the flag; --duration-secs applies only to attach targets",
};

pub const STRACE_CAPABILITIES: BackendCapabilities = BackendCapabilities {
    platform: "linux",
    kind: ProfileKind::Latency,
    backend: "strace",
    supports_pid: false,
    supports_threads: false,
    supports_frequency: false,
    supports_event: false,
    supports_call_graph: false,
    supports_no_symbols: true,
    supports_symbols_override: false,
    supports_symbolizer: false,
    duration: DurationSupport::Unsupported,
    supports_offcpu_method: false,
    unsupported_remedy: "strace traces syscalls without sampling overrides; remove the flag",
};

pub const MACOS_HEAP_CAPABILITIES: BackendCapabilities = BackendCapabilities {
    platform: "macos",
    kind: ProfileKind::Memory,
    backend: "macos_malloc_history",
    supports_pid: false,
    supports_threads: false,
    supports_frequency: false,
    supports_event: false,
    supports_call_graph: false,
    supports_no_symbols: true,
    supports_symbols_override: true,
    supports_symbolizer: false,
    duration: DurationSupport::Unsupported,
    supports_offcpu_method: false,
    unsupported_remedy: "malloc_history records allocations without sampling overrides; remove the flag",
};

#[must_use]
pub const fn macos_xctrace_capabilities(
    kind: ProfileKind,
    limit_launch: bool,
) -> BackendCapabilities {
    let duration = if limit_launch {
        DurationSupport::CommandWithLimit
    } else if matches!(kind, ProfileKind::Cpu) {
        DurationSupport::AttachOnly
    } else {
        DurationSupport::Unsupported
    };
    BackendCapabilities {
        platform: "macos",
        kind,
        backend: "macos_xctrace",
        supports_pid: matches!(kind, ProfileKind::Cpu),
        supports_threads: false,
        supports_frequency: false,
        supports_event: false,
        supports_call_graph: false,
        supports_no_symbols: !matches!(kind, ProfileKind::Cpu),
        supports_symbols_override: true,
        supports_symbolizer: false,
        duration,
        supports_offcpu_method: false,
        unsupported_remedy: "the selected template controls recording",
    }
}

#[must_use]
pub const fn linux_offcpu_capabilities(method: OffcpuMethod) -> BackendCapabilities {
    let (duration, unsupported_remedy) = match method {
        OffcpuMethod::PerfSched => (
            DurationSupport::Unsupported,
            "perf-sched does not support this override; remove the flag or pass --offcpu-method bpftrace for --duration-secs",
        ),
        OffcpuMethod::Bpftrace => (
            DurationSupport::Always,
            "bpftrace off-CPU tracing does not support sampling overrides; remove the flag",
        ),
        OffcpuMethod::PerfCpuClock => (
            DurationSupport::Unsupported,
            "cpu-clock measures on-CPU execution; use --offcpu-method perf-sched or bpftrace for off-CPU waits",
        ),
    };
    BackendCapabilities {
        platform: "linux",
        kind: ProfileKind::Offcpu,
        backend: "offcpu",
        supports_pid: false,
        supports_threads: false,
        supports_frequency: false,
        supports_event: false,
        supports_call_graph: false,
        supports_no_symbols: false,
        supports_symbols_override: true,
        supports_symbolizer: false,
        duration,
        supports_offcpu_method: true,
        unsupported_remedy,
    }
}

/// Returns the static capability description for a platform and profile kind.
///
/// Async profiles resolve dynamically between OS-thread recorders and
/// runtime collectors, so this returns `None` for `ProfileKind::Async`.
#[must_use]
pub fn backend_capabilities(platform: &str, kind: ProfileKind) -> Option<BackendCapabilities> {
    match (platform, kind) {
        ("linux", ProfileKind::Cpu) => Some(LINUX_PERF_CAPABILITIES),
        ("linux", ProfileKind::Memory) => Some(HEAPTRACK_CAPABILITIES),
        ("linux", ProfileKind::Latency) => Some(STRACE_CAPABILITIES),
        ("linux", ProfileKind::Offcpu) => Some(BackendCapabilities {
            platform: "linux",
            kind: ProfileKind::Offcpu,
            backend: "offcpu",
            supports_pid: false,
            supports_threads: false,
            supports_frequency: false,
            supports_event: false,
            supports_call_graph: false,
            supports_no_symbols: false,
            supports_symbols_override: true,
            supports_symbolizer: false,
            duration: DurationSupport::Always,
            supports_offcpu_method: true,
            unsupported_remedy: "remove the flag; off-CPU tracing does not support sampling overrides",
        }),
        ("macos", ProfileKind::Cpu | ProfileKind::Latency | ProfileKind::Offcpu) => {
            Some(macos_xctrace_capabilities(kind, false))
        }
        ("macos", ProfileKind::Memory) => Some(MACOS_HEAP_CAPABILITIES),
        _ => None,
    }
}

#[must_use]
pub fn profile_kind_name(kind: ProfileKind) -> &'static str {
    match kind {
        ProfileKind::Cpu => "cpu",
        ProfileKind::Memory => "memory",
        ProfileKind::Offcpu => "off-cpu",
        ProfileKind::Latency => "latency",
        ProfileKind::Async => "async",
    }
}

pub(crate) fn validate_static_invocation(
    invocation: &ProfileInvocation,
    platform: &str,
    mode: ValidationMode,
) -> BackendResult<()> {
    validate_target_and_scope(invocation, platform, mode)?;

    let check_command = matches!(mode, ValidationMode::Direct);
    if invocation.kind == ProfileKind::Async {
        return validate_async_controls(invocation, platform, mode);
    }

    let caps = match (platform, invocation.kind) {
        ("linux", ProfileKind::Offcpu) => match invocation.offcpu_method {
            Some(OffcpuChoice::PerfSched) => linux_offcpu_capabilities(OffcpuMethod::PerfSched),
            Some(OffcpuChoice::Bpftrace) => linux_offcpu_capabilities(OffcpuMethod::Bpftrace),
            None => {
                backend_capabilities(platform, invocation.kind).expect("linux offcpu capabilities")
            }
        },
        _ => backend_capabilities(platform, invocation.kind).ok_or_else(|| {
            format!(
                "{} profiling is not supported on {platform}",
                profile_kind_name(invocation.kind)
            )
        })?,
    };
    validate_controls_with_caps(
        ControlValues::from_invocation(invocation),
        caps,
        check_command,
    )
}

fn validate_target_and_scope(
    invocation: &ProfileInvocation,
    platform: &str,
    mode: ValidationMode,
) -> BackendResult<()> {
    let attaching = invocation.pid.is_some()
        || !invocation.tids.is_empty()
        || invocation.threads_of_pid.is_some();
    let attach_supported = (invocation.kind == ProfileKind::Cpu
        && matches!(platform, "linux" | "macos"))
        || (invocation.kind == ProfileKind::Memory && platform == "linux");
    if attaching && !attach_supported {
        return Err(format!(
            "{} profiling does not support attach targets on {platform}",
            profile_kind_name(invocation.kind)
        )
        .into());
    }
    if invocation.offcpu_method.is_some()
        && !matches!(invocation.kind, ProfileKind::Offcpu | ProfileKind::Async)
    {
        return Err("--offcpu-method is only available for offcpu and async profiles".into());
    }
    if invocation.async_backend.is_some() && invocation.kind != ProfileKind::Async {
        return Err("--async-backend is only available for async profiles".into());
    }
    let cargo_attach_only = matches!(mode, ValidationMode::CargoPreBuild { attach_only: true });
    let launching_command = match mode {
        ValidationMode::Direct => !invocation.command.is_empty(),
        ValidationMode::CargoPreBuild { attach_only } => !attach_only,
    };
    if invocation.tokio_console_addr.is_some() {
        validate_tokio_console_addr(invocation, launching_command)?;
    }
    if invocation.with_os_threads && invocation.kind != ProfileKind::Async {
        return Err("--with-os-threads is only available for async profiles".into());
    }
    if invocation.with_os_threads && (cargo_attach_only || !launching_command) {
        return Err("--with-os-threads requires a workload command (`-- <command>`)".into());
    }
    if invocation.async_backend == Some(AsyncBackendChoice::TokioConsole)
        && !invocation.with_os_threads
        && invocation.offcpu_method.is_some()
    {
        return Err("--offcpu-method cannot be combined with --async-backend tokio-console".into());
    }
    if !matches!(platform, "linux" | "macos") {
        return Err(format!(
            "{} profiling is not supported on {platform}",
            profile_kind_name(invocation.kind)
        )
        .into());
    }
    if platform == "macos" && invocation.offcpu_method.is_some() {
        return Err("--offcpu-method selects Linux recorders only. macOS uses System Trace".into());
    }
    Ok(())
}

fn validate_tokio_console_addr(
    invocation: &ProfileInvocation,
    launching_command: bool,
) -> BackendResult<()> {
    if invocation.kind != ProfileKind::Async {
        return Err("--tokio-console-addr is only available for async profiles".into());
    }
    if invocation.async_backend == Some(AsyncBackendChoice::OsThreads) {
        return Err(
            "--tokio-console-addr cannot be combined with --async-backend os-threads".into(),
        );
    }
    if let Some(raw_addr) = invocation.tokio_console_addr.as_deref() {
        let endpoint = crate::backends::async_runtime::AsyncEndpoint::parse(raw_addr)?;
        if launching_command
            && matches!(
                endpoint,
                crate::backends::async_runtime::AsyncEndpoint::UnixSocket(_)
            )
        {
            return Err(
                "Unix socket endpoints are supported for attach mode only; use http://host:port when launching a command"
                    .into(),
            );
        }
    }
    Ok(())
}

fn async_os_threads_capabilities(
    platform: &str,
    offcpu_method: Option<OffcpuChoice>,
) -> BackendCapabilities {
    match platform {
        "macos" => macos_xctrace_capabilities(ProfileKind::Async, false),
        "linux" => match offcpu_method {
            Some(OffcpuChoice::PerfSched) => linux_offcpu_capabilities(OffcpuMethod::PerfSched),
            Some(OffcpuChoice::Bpftrace) => linux_offcpu_capabilities(OffcpuMethod::Bpftrace),
            None => BackendCapabilities {
                supports_offcpu_method: true,
                ..backend_capabilities("linux", ProfileKind::Offcpu)
                    .expect("linux offcpu capabilities")
            },
        },
        _ => unreachable!("platform checked above"),
    }
}

fn validate_async_controls(
    invocation: &ProfileInvocation,
    platform: &str,
    mode: ValidationMode,
) -> BackendResult<()> {
    let check_command = matches!(mode, ValidationMode::Direct);
    let attach_only = matches!(mode, ValidationMode::CargoPreBuild { attach_only: true });
    let values = ControlValues::from_invocation(invocation);
    let tokio_available = async_collectors()
        .iter()
        .any(|c| c.backend_choice() == AsyncBackendChoice::TokioConsole);
    if invocation.async_backend == Some(AsyncBackendChoice::Hstl) {
        return validate_hstl_controls(invocation, values, platform, check_command);
    }

    if invocation.with_os_threads {
        if invocation.async_backend == Some(AsyncBackendChoice::OsThreads) {
            return Err(
                "--with-os-threads cannot be combined with --async-backend os-threads".into(),
            );
        }
        if !tokio_available {
            return Err(
                "--with-os-threads requires an async task collector (pass `--async-backend hstl` or build hotlap with `--features tokio-console`)"
                    .into(),
            );
        }
        return validate_dual_os_controls(invocation, values, platform, check_command);
    }

    if invocation.async_backend == Some(AsyncBackendChoice::TokioConsole) && !tokio_available {
        return Err(
            "tokio-console profiling requires building hotlap with `--features tokio-console`; install with `cargo install hotlap --features tokio-console` or pass `--async-backend os-threads`"
                .into(),
        );
    }

    let endpoint_requested = invocation.tokio_console_addr.is_some();
    if endpoint_requested && invocation.offcpu_method.is_some() && tokio_available {
        return Err(
            "--offcpu-method cannot be combined with --tokio-console-addr (async endpoint profiling)"
                .into(),
        );
    }

    let explicit_os_threads = invocation.async_backend == Some(AsyncBackendChoice::OsThreads);
    let linux_forced_offcpu = platform == "linux"
        && !endpoint_requested
        && invocation.offcpu_method.is_some()
        && invocation.async_backend != Some(AsyncBackendChoice::TokioConsole);
    let explicit_tokio_console = invocation.async_backend == Some(AsyncBackendChoice::TokioConsole);
    if (explicit_tokio_console
        || endpoint_requested
        || (tokio_available && !explicit_os_threads && !linux_forced_offcpu))
        && invocation.duration_secs == 0
    {
        return Err("--duration-secs must be positive for tokio-console profiling".into());
    }

    let auto_falls_back_to_os_threads = !tokio_available && !explicit_tokio_console;
    if explicit_os_threads || linux_forced_offcpu || auto_falls_back_to_os_threads {
        if auto_falls_back_to_os_threads
            && endpoint_requested
            && (attach_only || (check_command && invocation.command.is_empty()))
        {
            return Err(
                "OS worker-thread async profiling requires a workload command; pass `-- <command>` or use `--tokio-console-addr <URI>` with `--features tokio-console`"
                    .into(),
            );
        }
        let caps = async_os_threads_capabilities(platform, invocation.offcpu_method);
        return validate_controls_with_caps(values, caps, check_command);
    }

    // Explicit tokio-console ignores native symbol resolution on both platforms; in auto
    // mode on Linux, OS-thread fallback also rejects `--no-symbols`.
    let caps = BackendCapabilities {
        platform: if platform == "macos" {
            "macos"
        } else {
            "linux"
        },
        kind: ProfileKind::Async,
        backend: if explicit_tokio_console {
            "tokio_console"
        } else {
            "async"
        },
        supports_pid: false,
        supports_threads: false,
        supports_frequency: false,
        supports_event: false,
        supports_call_graph: false,
        supports_no_symbols: !explicit_tokio_console && platform != "linux",
        supports_symbols_override: true,
        supports_symbolizer: false,
        duration: DurationSupport::Always,
        supports_offcpu_method: platform == "linux",
        unsupported_remedy: "remove the flag; async profiling does not support this override",
    };
    validate_controls_with_caps(values, caps, check_command && !endpoint_requested)
}

fn validate_hstl_controls(
    invocation: &ProfileInvocation,
    values: ControlValues,
    platform: &str,
    check_command: bool,
) -> BackendResult<()> {
    if invocation.tokio_console_addr.is_some() {
        return Err(
            "--async-endpoint / --tokio-console-addr cannot be combined with --async-backend hstl"
                .into(),
        );
    }
    if invocation.with_os_threads {
        return validate_dual_os_controls(invocation, values, platform, check_command);
    }
    if invocation.offcpu_method.is_some() {
        return Err("--offcpu-method cannot be combined with --async-backend hstl".into());
    }
    let caps = BackendCapabilities {
        platform: if platform == "macos" {
            "macos"
        } else {
            "linux"
        },
        kind: ProfileKind::Async,
        backend: "hstl",
        supports_pid: false,
        supports_threads: false,
        supports_frequency: false,
        supports_event: false,
        supports_call_graph: false,
        supports_no_symbols: true,
        supports_symbols_override: true,
        supports_symbolizer: false,
        duration: DurationSupport::Unsupported,
        supports_offcpu_method: false,
        unsupported_remedy: "standalone hstl does not enforce --duration-secs; remove the flag or pair with --with-os-threads",
    };
    validate_controls_with_caps(values, caps, check_command)
}

fn validate_dual_os_controls(
    invocation: &ProfileInvocation,
    values: ControlValues,
    platform: &str,
    check_command: bool,
) -> BackendResult<()> {
    if invocation.duration_secs == 0 {
        return Err("--duration-secs must be positive for dual capture".into());
    }
    if platform == "linux" && invocation.offcpu_method == Some(OffcpuChoice::PerfSched) {
        return Err(
            "perf-sched has no folded stacks for --with-os-threads; use --offcpu-method bpftrace"
                .into(),
        );
    }
    let os_caps = match platform {
        "macos" => macos_xctrace_capabilities(ProfileKind::Async, true),
        "linux" => linux_offcpu_capabilities(OffcpuMethod::Bpftrace),
        _ => unreachable!("platform checked above"),
    };
    validate_controls_with_caps(values, os_caps, check_command)
}

#[derive(Clone, Copy)]
struct ControlValues<'a> {
    command_empty: bool,
    pid: Option<u32>,
    tids: &'a [u32],
    threads_of_pid: Option<u32>,
    frequency: u32,
    event: PerfEvent,
    call_graph: PerfCallGraph,
    symbols: bool,
    symbolizer: SymbolizerKind,
    duration_secs: u32,
    offcpu_method_set: bool,
}

impl<'a> ControlValues<'a> {
    fn from_invocation(invocation: &'a ProfileInvocation) -> Self {
        Self {
            command_empty: invocation.command.is_empty(),
            pid: invocation.pid,
            tids: &invocation.tids,
            threads_of_pid: invocation.threads_of_pid,
            frequency: invocation.frequency,
            event: invocation.event,
            call_graph: invocation.call_graph,
            symbols: invocation.symbols,
            symbolizer: invocation.symbolizer,
            duration_secs: invocation.duration_secs,
            offcpu_method_set: invocation.offcpu_method.is_some(),
        }
    }

    fn from_request(request: &'a ProfileRequest) -> Self {
        Self {
            command_empty: request.command.is_empty(),
            pid: request.pid,
            tids: &request.tids,
            threads_of_pid: request.threads_of_pid,
            frequency: request.frequency,
            event: request.event,
            call_graph: request.call_graph,
            symbols: request.symbols,
            symbolizer: request.symbolizer,
            duration_secs: request.duration_secs,
            offcpu_method_set: request.offcpu_method.is_some(),
        }
    }
}

pub(crate) fn validate_request_controls(
    request: &ProfileRequest,
    caps: BackendCapabilities,
) -> BackendResult<()> {
    validate_controls_with_caps(ControlValues::from_request(request), caps, true)
}

fn validate_controls_with_caps(
    values: ControlValues<'_>,
    caps: BackendCapabilities,
    check_command: bool,
) -> BackendResult<()> {
    validate_attach_target(values, caps, check_command)?;

    if let Some(control) = unsupported_control(values, caps) {
        return Err(format!(
            "{} does not support overriding {control} on {}; {}",
            caps.backend, caps.platform, caps.unsupported_remedy
        )
        .into());
    }
    if caps.backend == "offcpu"
        && caps.duration == DurationSupport::Always
        && values.duration_secs == 0
    {
        return Err("--duration-secs must be positive for bpftrace off-CPU profiling".into());
    }
    Ok(())
}

fn validate_attach_target(
    values: ControlValues<'_>,
    caps: BackendCapabilities,
    check_command: bool,
) -> BackendResult<()> {
    let attach_modes = usize::from(values.pid.is_some())
        + usize::from(!values.tids.is_empty())
        + usize::from(values.threads_of_pid.is_some());
    if attach_modes > 1 {
        return Err(format!(
            "{} accepts only one of --pid, --tid, or --threads-of-pid",
            caps.backend
        )
        .into());
    }
    if !caps.supports_threads && (values.threads_of_pid.is_some() || !values.tids.is_empty()) {
        return Err(format!(
            "{} cannot attach to individual threads; {}",
            caps.backend,
            if caps.supports_pid {
                "use --pid"
            } else {
                "pass a workload command with `-- <command>`"
            }
        )
        .into());
    }
    let has_attach =
        values.pid.is_some() || values.threads_of_pid.is_some() || !values.tids.is_empty();
    if let Some(pid) = values.pid {
        if !caps.supports_pid {
            return Err(format!(
                "{} currently supports command-driven workflows only",
                caps.backend
            )
            .into());
        }
        if (check_command && !values.command_empty) || !is_positive_i32_id(pid) {
            return Err(format!(
                "{} attach requires a positive PID and no command",
                caps.backend
            )
            .into());
        }
    } else if let Some(pid) = values.threads_of_pid {
        if (check_command && !values.command_empty) || !is_positive_i32_id(pid) {
            return Err(format!(
                "{} attach requires a positive PID for --threads-of-pid and no command",
                caps.backend
            )
            .into());
        }
    } else if !values.tids.is_empty() {
        if (check_command && !values.command_empty)
            || values
                .tids
                .iter()
                .copied()
                .any(|tid| !is_positive_i32_id(tid))
        {
            return Err(format!(
                "{} attach requires positive TIDs and no command",
                caps.backend
            )
            .into());
        }
    } else if check_command && values.command_empty {
        return Err(format!("{} requires a workload command", caps.backend).into());
    }

    if has_attach && values.duration_secs == 0 {
        return Err(format!(
            "--duration-secs must be positive for {} attach",
            caps.backend
        )
        .into());
    }
    Ok(())
}

fn is_positive_i32_id(id: u32) -> bool {
    id > 0 && i32::try_from(id).is_ok()
}

fn unsupported_sampling_control(
    values: ControlValues<'_>,
    caps: BackendCapabilities,
) -> Option<&'static str> {
    if !caps.supports_frequency && values.frequency != DEFAULT_SAMPLE_FREQUENCY {
        Some("--frequency")
    } else if !caps.supports_event && values.event != PerfEvent::Default {
        Some("--event")
    } else if !caps.supports_call_graph && values.call_graph != PerfCallGraph::Dwarf {
        Some("--call-graph")
    } else if !caps.supports_symbols_override && values.symbols {
        Some("--symbols")
    } else if !caps.supports_no_symbols && !values.symbols {
        Some("--no-symbols")
    } else if !caps.supports_symbolizer && values.symbolizer != SymbolizerKind::RustAddr2line {
        Some("--symbolizer")
    } else {
        None
    }
}

fn unsupported_control(
    values: ControlValues<'_>,
    caps: BackendCapabilities,
) -> Option<&'static str> {
    if let Some(control) = unsupported_sampling_control(values, caps) {
        return Some(control);
    }
    let duration_unsupported = match caps.duration {
        DurationSupport::Always | DurationSupport::CommandWithLimit => false,
        DurationSupport::AttachOnly => {
            values.pid.is_none()
                && values.threads_of_pid.is_none()
                && values.tids.is_empty()
                && values.duration_secs != DEFAULT_PROFILE_DURATION_SECS
        }
        DurationSupport::Unsupported => values.duration_secs != DEFAULT_PROFILE_DURATION_SECS,
    };
    if duration_unsupported {
        Some("--duration-secs")
    } else if !caps.supports_offcpu_method && values.offcpu_method_set {
        Some("--offcpu-method")
    } else {
        None
    }
}
