#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", test))]
use std::time::Duration;

use crate::artifacts::ArtifactLayout;
use crate::backends::{BackendResult, ProfileRequest, ProfileResult};
use crate::process::CommandRunner;
#[cfg(any(target_os = "linux", test))]
use crate::process::FinalizationScope;
#[cfg(target_os = "linux")]
use crate::tools::ResolvedTool;
#[cfg(target_os = "linux")]
use crate::tools::{GZIP, ZSTD};

#[cfg(target_os = "linux")]
const MAX_STDERR_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const POLL_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(target_os = "linux")]
const GDB_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const FLUSH_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(target_os = "linux")]
const HELPER_STOP_GRACE: Duration = Duration::from_secs(2);

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct HeaptrackAssets {
    pub(super) env_checker: PathBuf,
    pub(super) interpreter: PathBuf,
    pub(super) inject_lib: PathBuf,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CompressorKind {
    Zstd,
    Gzip,
}

#[cfg(target_os = "linux")]
impl CompressorKind {
    const fn extension(self) -> &'static str {
        match self {
            Self::Zstd => "zst",
            Self::Gzip => "gz",
        }
    }

    const fn args() -> &'static [&'static str] {
        &["-c"]
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StopReason {
    DurationElapsed,
    TargetExited,
    Cancelled(i32),
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AttachConfig {
    pub(super) pid: u32,
    pub(super) duration: Duration,
    pub(super) poll_interval: Duration,
    pub(super) flush_timeout: Duration,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PipelinePoll {
    pub(super) interpret_status: Option<i32>,
    pub(super) compressor_status: Option<i32>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AttachOutcome {
    pub(super) stop_reason: StopReason,
    pub(super) stop_warning: Option<String>,
    pub(super) interpret_status: Option<i32>,
    pub(super) compressor_status: Option<i32>,
    pub(super) interpret_stderr: Vec<u8>,
    pub(super) compressor_stderr: Vec<u8>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AttachError {
    pub(super) message: String,
    pub(super) interpret_stderr: Vec<u8>,
    pub(super) compressor_stderr: Vec<u8>,
    pub(super) stop_warning: Option<String>,
    pub(super) remove_empty_raw: bool,
}

#[cfg(any(target_os = "linux", test))]
pub(super) trait AttachHooks {
    fn inject(&mut self) -> Result<(), String>;
    fn target_matches_live(&mut self) -> bool;
    fn cancellation_signal(&mut self) -> Option<i32>;
    fn cancellation_repeated(&mut self) -> bool;
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, duration: Duration);
    fn poll_pipeline(&mut self) -> std::io::Result<PipelinePoll>;
    fn stop_target(&mut self) -> Result<(), String>;
    fn close_keepalive(&mut self);
    fn wait_interpret(&mut self, timeout: Duration) -> std::io::Result<Option<i32>>;
    fn wait_compressor(&mut self, timeout: Duration) -> std::io::Result<Option<i32>>;
    fn stop_helpers(&mut self);
    fn take_outputs(&mut self) -> (Vec<u8>, Vec<u8>);
}

#[cfg(not(target_os = "linux"))]
pub(super) fn profile_attach<R: CommandRunner>(
    _runner: &R,
    _request: &ProfileRequest,
    _layout: &ArtifactLayout,
    _started_at_unix_ms: u128,
) -> BackendResult<ProfileResult> {
    Err("heaptrack runtime attach (--pid) is only supported on Linux".into())
}

#[cfg(target_os = "linux")]
struct AttachPreflight {
    pid: u32,
    assets: HeaptrackAssets,
    gdb_tool: ResolvedTool,
    compressor: ResolvedCompressor,
    identity: crate::platform::ProcessIdentity,
    ptrace_scope: Option<u32>,
    dlopen_expr: String,
    tool_versions: Vec<crate::tools::ToolVersion>,
}

#[cfg(target_os = "linux")]
fn run_attach_preflight<R: CommandRunner>(
    runner: &R,
    request: &ProfileRequest,
) -> BackendResult<AttachPreflight> {
    use crate::platform::{read_process_identity, read_ptrace_scope};
    use crate::tools::{GDB, HEAPTRACK, HEAPTRACK_PRINT};

    let pid = request.pid.ok_or("heaptrack attach requires --pid")?;
    if pid == 0 {
        return Err("heaptrack attach requires a positive --pid".into());
    }
    let heaptrack_tool = runner.resolve_tool(&HEAPTRACK)?;
    let heaptrack_print_tool = runner.resolve_tool(&HEAPTRACK_PRINT)?;
    let gdb_tool = runner.resolve_tool(&GDB)?;
    let compressor = resolve_compressor(runner)?;
    let assets = resolve_heaptrack_assets(&heaptrack_tool.path)?;
    let identity = read_process_identity(pid)
        .ok_or_else(|| format!("target process {pid} does not exist or cannot be inspected"))?;
    let ptrace_scope = read_ptrace_scope();
    let dlopen_expr = query_dlopen_expr(runner, &assets)?;
    let tool_versions = vec![
        tool_version_from_resolved(heaptrack_tool),
        tool_version_from_resolved(heaptrack_print_tool),
        tool_version_from_resolved(gdb_tool.clone()),
        tool_version_from_resolved(compressor.tool.clone()),
    ];
    Ok(AttachPreflight {
        pid,
        assets,
        gdb_tool,
        compressor,
        identity,
        ptrace_scope,
        dlopen_expr,
        tool_versions,
    })
}

#[cfg(target_os = "linux")]
pub(super) fn profile_attach<R: CommandRunner>(
    runner: &R,
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    started_at_unix_ms: u128,
) -> BackendResult<ProfileResult> {
    use crate::process::CancellationScope;

    let _scope = CancellationScope::enter()?;
    let preflight = run_attach_preflight(runner, request)?;
    let pid = preflight.pid;

    layout.prepare()?;
    std::fs::write(layout.command_txt(), format!("pid:{pid}\n"))?;

    let raw_output = layout.raw_profile(&format!(
        "heaptrack.{}",
        preflight.compressor.kind.extension()
    ));
    let fifo = AttachFifo::create(&preflight.identity)?;
    let mut hooks = LiveAttachHooks::spawn(
        &preflight.assets,
        &preflight.gdb_tool,
        &preflight.compressor,
        &raw_output,
        preflight.identity,
        preflight.dlopen_expr,
        fifo,
        preflight.ptrace_scope,
    )
    .inspect_err(|err| {
        let _ = std::fs::remove_file(&raw_output);
        let _ = crate::beam::detect::write_log(layout.tool_errors_log(), format!("{err}\n"));
    })?;

    let config = AttachConfig {
        pid,
        duration: Duration::from_secs(u64::from(request.duration_secs)),
        poll_interval: POLL_INTERVAL,
        flush_timeout: FLUSH_TIMEOUT,
    };
    let outcome = match run_attach_lifecycle(&config, &mut hooks) {
        Ok(outcome) => outcome,
        Err(error) => {
            if error.remove_empty_raw || !super::is_non_empty_file(&raw_output) {
                let _ = std::fs::remove_file(&raw_output);
            }
            let combined_stderr =
                format_pipeline_stderr(&error.interpret_stderr, &error.compressor_stderr);
            crate::beam::detect::write_log(layout.stdout_log(), "")?;
            crate::beam::detect::write_log(layout.stderr_log(), &combined_stderr)?;
            let tool_error = format_tool_errors(
                &combined_stderr,
                error.stop_warning.as_deref(),
                Some(&error.message),
            );
            crate::beam::detect::write_log(layout.tool_errors_log(), tool_error)?;
            return Err(error.message.into());
        }
    };

    // Ensure the FIFO temporary directory is removed before finalization.
    drop(hooks);

    let combined_stderr =
        format_pipeline_stderr(&outcome.interpret_stderr, &outcome.compressor_stderr);
    crate::beam::detect::write_log(layout.stdout_log(), "")?;
    crate::beam::detect::write_log(layout.stderr_log(), &combined_stderr)?;

    let print_stdout = finalize_raw_output(
        runner,
        layout,
        &raw_output,
        &combined_stderr,
        outcome.stop_warning.as_deref(),
    )?;
    publish_attach_artifacts(
        runner,
        request,
        layout,
        started_at_unix_ms,
        pid,
        raw_output,
        preflight.tool_versions,
        &outcome,
        &combined_stderr,
        &print_stdout,
    )
}

#[cfg(target_os = "linux")]
fn finalize_raw_output<R: CommandRunner>(
    runner: &R,
    layout: &ArtifactLayout,
    raw_output: &Path,
    combined_stderr: &str,
    stop_warning: Option<&str>,
) -> BackendResult<String> {
    if !super::is_non_empty_file(raw_output) {
        let error = format!(
            "heaptrack attach produced an empty or missing raw artifact at {}",
            raw_output.display()
        );
        let tool_error = format_tool_errors(combined_stderr, stop_warning, Some(&error));
        crate::beam::detect::write_log(layout.tool_errors_log(), tool_error)?;
        return Err(error.into());
    }
    let _finalization = FinalizationScope::enter();
    let print_output = runner.run(&super::build_heaptrack_print_command(raw_output))?;
    if print_output.status_code != Some(0) {
        let error = format!(
            "heaptrack_print exited with {:?}: {}",
            print_output.status_code,
            String::from_utf8_lossy(&print_output.stderr)
        );
        let tool_error = format_tool_errors(combined_stderr, stop_warning, Some(&error));
        crate::beam::detect::write_log(layout.tool_errors_log(), tool_error)?;
        return Err(error.into());
    }
    Ok(String::from_utf8_lossy(&print_output.stdout).into_owned())
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn publish_attach_artifacts<R: CommandRunner>(
    runner: &R,
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    started_at_unix_ms: u128,
    pid: u32,
    raw_output: PathBuf,
    tool_versions: Vec<crate::tools::ToolVersion>,
    outcome: &AttachOutcome,
    combined_stderr: &str,
    summary_text: &str,
) -> BackendResult<ProfileResult> {
    use crate::backends::{ProfileCompletion, WorkloadOutcome};
    use crate::capture::CaptureRecord;
    use crate::manifest::{BackendName, RunManifest};
    use crate::parsers::heaptrack::{parse_heaptrack_summary, render_heaptrack_summary_text};
    use crate::summary::heap::summarize_heaptrack;

    let summary = parse_heaptrack_summary(summary_text);
    let heap_summary = summarize_heaptrack(summary_text);
    std::fs::write(
        layout.summary_txt(),
        render_heaptrack_summary_text(&summary),
    )?;
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&heap_summary)?),
    )?;
    let tool_error = format_tool_errors(combined_stderr, outcome.stop_warning.as_deref(), None);
    crate::beam::detect::write_log(layout.tool_errors_log(), tool_error)?;

    let exit_status = match outcome.stop_reason {
        StopReason::DurationElapsed | StopReason::TargetExited => Some(0),
        StopReason::Cancelled(sig) => Some(128 + sig),
    };
    let mut manifest = RunManifest {
        name: request.name.clone(),
        command: request.command.clone(),
        cwd: std::env::current_dir()?,
        profile_kind: request.kind,
        requested_backend: BackendName::Heaptrack,
        actual_backend: BackendName::Heaptrack,
        fallback_reason: None,
        platform: std::env::consts::OS.to_string(),
        started_at_unix_ms,
        ended_at_unix_ms: Some(super::unix_ms_now()),
        exit_status,
        requested_controls: request.requested_controls(),
        measurement: None,
        record_target: "process".to_string(),
        duration_secs: Some(request.duration_secs),
        tool_versions,
        artifacts: {
            let mut artifacts = layout.standard_manifest_artifacts();
            artifacts.push(raw_output);
            artifacts
        },
        diagnostics: attach_diagnostics(pid, outcome.stop_reason, outcome.stop_warning.as_deref()),
    };
    let completion = match outcome.stop_reason {
        StopReason::DurationElapsed => ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::DurationLimited,
            cancellation_signal: runner.cancellation_signal(),
        },
        StopReason::TargetExited => ProfileCompletion {
            recorder_status: Some(0),
            workload: WorkloadOutcome::Unobserved,
            cancellation_signal: runner.cancellation_signal(),
        },
        StopReason::Cancelled(sig) => ProfileCompletion {
            recorder_status: Some(128 + sig),
            workload: WorkloadOutcome::Unobserved,
            cancellation_signal: Some(sig).or_else(|| runner.cancellation_signal()),
        },
    };
    CaptureRecord::from_heaptrack_with_pid(&manifest, &heap_summary, completion, Some(pid))
        .publish_manifest_and_capture(layout, &mut manifest)?;

    Ok(ProfileResult {
        layout: layout.clone(),
        manifest,
        completion,
    })
}

#[cfg(any(target_os = "linux", test))]
fn fail_and_cleanup<H: AttachHooks>(
    hooks: &mut H,
    message: String,
    stop_warning: Option<String>,
    remove_empty_raw: bool,
) -> AttachError {
    hooks.close_keepalive();
    hooks.stop_helpers();
    let (interpret_stderr, compressor_stderr) = hooks.take_outputs();
    AttachError {
        message,
        interpret_stderr,
        compressor_stderr,
        stop_warning,
        remove_empty_raw,
    }
}

#[cfg(any(target_os = "linux", test))]
enum WaitOutcome {
    Stop(StopReason),
    Aborted,
    PipelineFailed(String),
}

#[cfg(any(target_os = "linux", test))]
fn wait_for_stop<H: AttachHooks>(config: &AttachConfig, hooks: &mut H) -> WaitOutcome {
    loop {
        match hooks.poll_pipeline() {
            Ok(poll) => {
                if let Some(status) = poll.interpret_status {
                    return WaitOutcome::PipelineFailed(format!(
                        "heaptrack_interpret exited prematurely during attach with status {status}"
                    ));
                }
                if let Some(status) = poll.compressor_status {
                    return WaitOutcome::PipelineFailed(format!(
                        "heaptrack compressor exited prematurely during attach with status {status}"
                    ));
                }
            }
            Err(err) => {
                return WaitOutcome::PipelineFailed(format!(
                    "failed to poll heaptrack pipeline: {err}"
                ));
            }
        }

        if hooks.cancellation_repeated() {
            return WaitOutcome::Aborted;
        }
        if let Some(sig) = hooks.cancellation_signal() {
            return WaitOutcome::Stop(StopReason::Cancelled(sig));
        }
        if !hooks.target_matches_live() {
            return WaitOutcome::Stop(StopReason::TargetExited);
        }
        let elapsed = hooks.elapsed();
        if elapsed >= config.duration {
            return WaitOutcome::Stop(StopReason::DurationElapsed);
        }
        hooks.sleep(
            config
                .poll_interval
                .min(config.duration.saturating_sub(elapsed)),
        );
    }
}

#[cfg(any(target_os = "linux", test))]
fn wait_helper_exit<H: AttachHooks>(
    hooks: &mut H,
    label: &str,
    timeout: Duration,
    stop_warning: Option<&str>,
    is_interpret: bool,
) -> Result<i32, AttachError> {
    let result = if is_interpret {
        hooks.wait_interpret(timeout)
    } else {
        hooks.wait_compressor(timeout)
    };
    match result {
        Ok(Some(status)) => Ok(status),
        Ok(None) => {
            let message = if hooks.cancellation_repeated() {
                format!("{label} flush aborted by repeated cancellation")
            } else {
                format!(
                    "{label} did not finish within {}s after detach",
                    timeout.as_secs()
                )
            };
            Err(fail_and_cleanup(
                hooks,
                message,
                stop_warning.map(str::to_owned),
                false,
            ))
        }
        Err(err) => Err(fail_and_cleanup(
            hooks,
            format!("failed while waiting for {label}: {err}"),
            stop_warning.map(str::to_owned),
            false,
        )),
    }
}

#[cfg(any(target_os = "linux", test))]
fn check_pre_inject<H: AttachHooks>(
    config: &AttachConfig,
    hooks: &mut H,
) -> Result<(), AttachError> {
    if hooks.cancellation_repeated() {
        return Err(fail_and_cleanup(
            hooks,
            format!(
                "heaptrack attach to pid {} aborted by repeated cancellation before injection",
                config.pid
            ),
            None,
            true,
        ));
    }
    if let Some(sig) = hooks.cancellation_signal() {
        return Err(fail_and_cleanup(
            hooks,
            format!(
                "heaptrack attach to pid {} cancelled by signal {sig} before injection",
                config.pid
            ),
            None,
            true,
        ));
    }
    if !hooks.target_matches_live() {
        return Err(fail_and_cleanup(
            hooks,
            format!(
                "target process {} exited before heaptrack injection",
                config.pid
            ),
            None,
            true,
        ));
    }
    if let Err(message) = hooks.inject() {
        return Err(fail_and_cleanup(hooks, message, None, true));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn detach_target<H: AttachHooks>(
    config: &AttachConfig,
    hooks: &mut H,
    stop_reason: &mut StopReason,
) -> Result<Option<String>, AttachError> {
    if *stop_reason == StopReason::TargetExited {
        return Ok(None);
    }
    if hooks.cancellation_repeated() {
        return Err(fail_and_cleanup(
            hooks,
            format!(
                "heaptrack attach to pid {} aborted by repeated cancellation during detach",
                config.pid
            ),
            None,
            false,
        ));
    }
    if !hooks.target_matches_live() {
        if *stop_reason == StopReason::DurationElapsed {
            *stop_reason = StopReason::TargetExited;
            return Ok(None);
        }
        return Ok(Some(format!(
            "target process {} exited before heaptrack_stop() ran",
            config.pid
        )));
    }
    match hooks.stop_target() {
        Ok(()) => Ok(None),
        Err(err) if hooks.cancellation_repeated() => Err(fail_and_cleanup(
            hooks,
            format!(
                "heaptrack attach to pid {} aborted by repeated cancellation during detach: {err}",
                config.pid
            ),
            None,
            false,
        )),
        Err(err) => Ok(Some(err)),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn run_attach_lifecycle<H: AttachHooks>(
    config: &AttachConfig,
    hooks: &mut H,
) -> Result<AttachOutcome, AttachError> {
    check_pre_inject(config, hooks)?;

    let mut stop_reason = match wait_for_stop(config, hooks) {
        WaitOutcome::Aborted => {
            return Err(fail_and_cleanup(
                hooks,
                format!(
                    "heaptrack attach to pid {} aborted by repeated cancellation",
                    config.pid
                ),
                None,
                false,
            ));
        }
        WaitOutcome::PipelineFailed(message) => {
            let _finalization = FinalizationScope::enter();
            let stop_warning = (!hooks.cancellation_repeated() && hooks.target_matches_live())
                .then(|| hooks.stop_target().err())
                .flatten();
            return Err(fail_and_cleanup(hooks, message, stop_warning, false));
        }
        WaitOutcome::Stop(reason) => reason,
    };

    let _finalization = FinalizationScope::enter();
    let stop_warning = detach_target(config, hooks, &mut stop_reason)?;

    // Close the parent FIFO keepalive fd so heaptrack_interpret observes EOF.
    hooks.close_keepalive();

    let interpret_status = wait_helper_exit(
        hooks,
        "heaptrack_interpret",
        config.flush_timeout,
        stop_warning.as_deref(),
        true,
    )?;
    let compressor_status = wait_helper_exit(
        hooks,
        "heaptrack compressor",
        config.flush_timeout,
        stop_warning.as_deref(),
        false,
    )?;

    if interpret_status != 0 || compressor_status != 0 {
        let message = if interpret_status != 0 && compressor_status != 0 {
            format!(
                "heaptrack_interpret exited with status {interpret_status} and compressor exited with status {compressor_status}"
            )
        } else if interpret_status != 0 {
            format!("heaptrack_interpret exited with status {interpret_status}")
        } else {
            format!("heaptrack compressor exited with status {compressor_status}")
        };
        return Err(fail_and_cleanup(hooks, message, stop_warning, false));
    }

    let (interpret_stderr, compressor_stderr) = hooks.take_outputs();
    Ok(AttachOutcome {
        stop_reason,
        stop_warning,
        interpret_status: Some(interpret_status),
        compressor_status: Some(compressor_status),
        interpret_stderr,
        compressor_stderr,
    })
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn heaptrack_asset_paths(heaptrack_bin: &Path) -> Option<HeaptrackAssets> {
    let prefix = heaptrack_bin.parent()?.parent()?;
    for rel in ["lib/heaptrack", "lib64/heaptrack", "libexec/heaptrack"] {
        let lib_dir = prefix.join(rel);
        let candidate = assets_under_lib_dir(&lib_dir);
        if candidate.env_checker.is_file()
            && candidate.interpreter.is_file()
            && candidate.inject_lib.is_file()
        {
            return Some(candidate);
        }
    }
    if let Ok(entries) = std::fs::read_dir(prefix.join("lib")) {
        for entry in entries.flatten() {
            let candidate = assets_under_lib_dir(&entry.path().join("heaptrack"));
            if candidate.env_checker.is_file()
                && candidate.interpreter.is_file()
                && candidate.inject_lib.is_file()
            {
                return Some(candidate);
            }
        }
    }
    Some(assets_under_lib_dir(&prefix.join("lib").join("heaptrack")))
}

#[cfg(any(target_os = "linux", test))]
fn assets_under_lib_dir(lib_dir: &Path) -> HeaptrackAssets {
    let libexec_dir = lib_dir.join("libexec");
    HeaptrackAssets {
        env_checker: libexec_dir.join("heaptrack_env"),
        interpreter: libexec_dir.join("heaptrack_interpret"),
        inject_lib: lib_dir.join("libheaptrack_inject.so"),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn escape_c_string(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn validate_dlopen_expr(raw: &str) -> BackendResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("heaptrack_env dlopen returned an empty expression".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("heaptrack_env dlopen returned control characters or multiple lines".into());
    }
    Ok(trimmed.to_owned())
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn gdb_stderr_indicates_failure(stderr: &str) -> bool {
    const FAILURE_PATTERNS: &[&str] = &[
        "no symbol \"heaptrack_inject\"",
        "no symbol \"heaptrack_stop\"",
        "no symbol table",
        "you can't do that without a process to debug",
        "the program is not being run",
        "program received signal",
        "program terminated with signal",
        "stopped while in a function called from gdb",
        "an error occurred while in a function called from gdb",
        "cannot execute this command while the target is running",
        "evaluation of the expression",
        "could not attach to process",
        "ptrace:",
        "operation not permitted",
        "no such process",
        "cannot access memory",
        "error while loading shared libraries",
        "function \"dlmopen\" not defined",
        "function \"dlopen\" not defined",
        "no symbol \"dlmopen\"",
        "no symbol \"dlopen\"",
    ];
    let lowered = stderr.to_ascii_lowercase();
    FAILURE_PATTERNS
        .iter()
        .any(|pattern| lowered.contains(pattern))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn format_inject_failure(
    pid: u32,
    status: Option<i32>,
    output: &str,
    ptrace_scope: Option<u32>,
) -> String {
    let detail = output.trim();
    let mut message = if detail.is_empty() {
        format!("gdb failed to inject heaptrack into pid {pid} (exit {status:?})")
    } else {
        format!("gdb failed to inject heaptrack into pid {pid} (exit {status:?}): {detail}")
    };
    if let Some(scope) = ptrace_scope
        && scope > 0
    {
        let lowered = detail.to_ascii_lowercase();
        if !lowered.contains("no such process")
            && (lowered.contains("ptrace")
                || lowered.contains("operation not permitted")
                || lowered.contains("could not attach"))
        {
            use std::fmt::Write as _;
            let _ = write!(
                message,
                "; hint: /proc/sys/kernel/yama/ptrace_scope is {scope}; attaching to an existing process requires ptrace_scope=0 or CAP_SYS_PTRACE"
            );
        }
    }
    message
}

#[cfg(target_os = "linux")]
struct ResolvedCompressor {
    kind: CompressorKind,
    tool: ResolvedTool,
}

#[cfg(target_os = "linux")]
fn resolve_compressor<R: CommandRunner>(runner: &R) -> BackendResult<ResolvedCompressor> {
    match runner.resolve_tool(&ZSTD) {
        Ok(tool) => Ok(ResolvedCompressor {
            kind: CompressorKind::Zstd,
            tool,
        }),
        Err(zstd_err) => match runner.resolve_tool(&GZIP) {
            Ok(tool) => Ok(ResolvedCompressor {
                kind: CompressorKind::Gzip,
                tool,
            }),
            Err(gzip_err) => Err(format!(
                "heaptrack attach requires zstd or gzip for compression (zstd: {zstd_err}; gzip: {gzip_err})"
            )
            .into()),
        },
    }
}

#[cfg(target_os = "linux")]
fn tool_version_from_resolved(resolved: ResolvedTool) -> crate::tools::ToolVersion {
    crate::tools::ToolVersion {
        name: resolved.name,
        path: Some(resolved.path),
        source: Some(resolved.source),
        version: resolved.version,
        error: None,
    }
}

#[cfg(target_os = "linux")]
fn resolve_heaptrack_assets(heaptrack_path: &str) -> BackendResult<HeaptrackAssets> {
    let canonical = std::fs::canonicalize(heaptrack_path).map_err(|err| {
        format!("failed to resolve heaptrack binary path '{heaptrack_path}': {err}")
    })?;
    let assets = heaptrack_asset_paths(&canonical).ok_or_else(|| {
        format!(
            "cannot derive heaptrack helper paths from '{}'",
            canonical.display()
        )
    })?;
    let missing: Vec<_> = [&assets.env_checker, &assets.interpreter, &assets.inject_lib]
        .into_iter()
        .filter(|path| !path.is_file())
        .map(|path| path.display().to_string())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "heaptrack attach helper files missing for '{}': {}",
            canonical.display(),
            missing.join(", ")
        )
        .into());
    }
    Ok(assets)
}

#[cfg(target_os = "linux")]
fn query_dlopen_expr<R: CommandRunner>(
    runner: &R,
    assets: &HeaptrackAssets,
) -> BackendResult<String> {
    use crate::process::CommandSpec;

    let cmd = CommandSpec::new(assets.env_checker.display().to_string())
        .arg("dlopen")
        .arg(assets.inject_lib.display().to_string())
        .capture_output();
    let output = runner.run(&cmd)?;
    if output.status_code != Some(0) {
        return Err(format!(
            "heaptrack_env dlopen exited with {:?}: {}",
            output.status_code,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_dlopen_expr(&stdout)
}

#[cfg(target_os = "linux")]
struct AttachFifo {
    _tempdir: tempfile::TempDir,
    path_str: String,
    keepalive: Option<std::os::fd::OwnedFd>,
    interpret_stdin: Option<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "linux")]
impl AttachFifo {
    fn create(identity: &crate::platform::ProcessIdentity) -> BackendResult<Self> {
        use rustix::fs::{AtFlags, CWD, Mode, OFlags, Uid, chmodat, chownat, mkfifoat, openat};

        let tempdir = tempfile::Builder::new()
            .prefix("hotlap-heaptrack-")
            .tempdir()?;
        let euid = rustix::process::geteuid();
        let chown_to_target = euid.is_root() && identity.uid.is_some_and(|uid| uid != 0);

        let dir_mode = if chown_to_target {
            Mode::RUSR | Mode::WUSR | Mode::XUSR | Mode::XGRP | Mode::XOTH
        } else {
            Mode::RUSR | Mode::WUSR | Mode::XUSR
        };
        chmodat(CWD, tempdir.path(), dir_mode, AtFlags::empty())?;

        let path = tempdir.path().join("heaptrack.fifo");
        let path_str = path
            .to_str()
            .ok_or("heaptrack FIFO path is not valid UTF-8")?
            .to_owned();
        if path_str.chars().any(char::is_control) {
            return Err("heaptrack FIFO path contains control characters".into());
        }

        let fifo_mode = Mode::RUSR | Mode::WUSR;
        mkfifoat(CWD, &path, fifo_mode)?;
        chmodat(CWD, &path, fifo_mode, AtFlags::empty())?;

        if chown_to_target && let Some(uid) = identity.uid {
            chownat(CWD, &path, Some(Uid::from_raw(uid)), None, AtFlags::empty())?;
        }

        // Open O_RDWR | O_NONBLOCK | O_CLOEXEC first so opening O_RDONLY does
        // not block and heaptrack_interpret will not observe EOF before gdb
        // injects libheaptrack_inject.so.
        let keepalive = openat(
            CWD,
            &path,
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let interpret_stdin = openat(CWD, &path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;

        Ok(Self {
            _tempdir: tempdir,
            path_str,
            keepalive: Some(keepalive),
            interpret_stdin: Some(interpret_stdin),
        })
    }

    fn take_interpret_stdin(&mut self) -> Option<std::os::fd::OwnedFd> {
        self.interpret_stdin.take()
    }

    fn close_keepalive(&mut self) {
        let _ = self.keepalive.take();
    }

    fn path_str(&self) -> &str {
        &self.path_str
    }
}

#[cfg(target_os = "linux")]
struct LiveAttachHooks {
    gdb: ResolvedTool,
    identity: crate::platform::ProcessIdentity,
    dlopen_expr: String,
    fifo: AttachFifo,
    ptrace_scope: Option<u32>,
    owns_recording: bool,
    started: std::time::Instant,
    interpret: crate::process::ManagedChild,
    compressor: crate::process::ManagedChild,
    interpret_status: Option<i32>,
    compressor_status: Option<i32>,
    interpret_stdout: Vec<u8>,
    interpret_stderr: Vec<u8>,
    compressor_stdout: Vec<u8>,
    compressor_stderr: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl LiveAttachHooks {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        assets: &HeaptrackAssets,
        gdb: &ResolvedTool,
        compressor: &ResolvedCompressor,
        raw_output: &Path,
        identity: crate::platform::ProcessIdentity,
        dlopen_expr: String,
        mut fifo: AttachFifo,
        ptrace_scope: Option<u32>,
    ) -> BackendResult<Self> {
        use crate::process::{CommandSpec, spawn_managed_child};

        let (pipe_read, pipe_write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        let raw_file = std::fs::File::create(raw_output)?;
        let compressor_stdout = std::os::fd::OwnedFd::from(raw_file);
        let interpret_stdin = fifo
            .take_interpret_stdin()
            .ok_or("heaptrack FIFO stdin already consumed")?;

        let interpret_cmd = CommandSpec::new(assets.interpreter.display().to_string());
        let mut interpret =
            spawn_managed_child(&interpret_cmd, &[], Some(interpret_stdin), Some(pipe_write))?;

        let compressor_cmd = CommandSpec::new(&compressor.tool.launch_program)
            .args(compressor.tool.launch_args.iter().cloned())
            .args(CompressorKind::args().iter().copied());
        let compressor_child = match spawn_managed_child(
            &compressor_cmd,
            &[],
            Some(pipe_read),
            Some(compressor_stdout),
        ) {
            Ok(child) => child,
            Err(err) => {
                fifo.close_keepalive();
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let _ = interpret.terminate_now(
                    HELPER_STOP_GRACE,
                    &mut stdout,
                    &mut stderr,
                    MAX_STDERR_BYTES,
                );
                return Err(format!("failed to spawn heaptrack compressor: {err}").into());
            }
        };

        Ok(Self {
            gdb: gdb.clone(),
            identity,
            dlopen_expr,
            fifo,
            ptrace_scope,
            owns_recording: false,
            started: std::time::Instant::now(),
            interpret,
            compressor: compressor_child,
            interpret_status: None,
            compressor_status: None,
            interpret_stdout: Vec::new(),
            interpret_stderr: Vec::new(),
            compressor_stdout: Vec::new(),
            compressor_stderr: Vec::new(),
        })
    }

    fn drain_both(&mut self) -> std::io::Result<()> {
        self.interpret.drain_outputs(
            &mut self.interpret_stdout,
            &mut self.interpret_stderr,
            MAX_STDERR_BYTES,
        )?;
        self.compressor.drain_outputs(
            &mut self.compressor_stdout,
            &mut self.compressor_stderr,
            MAX_STDERR_BYTES,
        )?;
        Ok(())
    }

    fn build_gdb_inject_command(&self) -> crate::process::CommandSpec {
        use crate::process::CommandSpec;

        let escaped_fifo = escape_c_string(self.fifo.path_str());
        CommandSpec::new(&self.gdb.launch_program)
            .args(self.gdb.launch_args.iter().cloned())
            .args([
                "--batch".to_string(),
                "-n".to_string(),
                "-iex=set auto-solib-add off".to_string(),
                "-iex=set language c".to_string(),
                "-p".to_string(),
                self.identity.pid.to_string(),
                "--eval-command=sharedlibrary libc.so".to_string(),
                "--eval-command=sharedlibrary libdl".to_string(),
                format!("--eval-command=call (void) {}", self.dlopen_expr),
                "--eval-command=sharedlibrary libheaptrack_inject".to_string(),
                format!("--eval-command=call (void) heaptrack_inject(\"{escaped_fifo}\")"),
                "--eval-command=detach".to_string(),
            ])
    }

    fn build_gdb_stop_command(&self) -> crate::process::CommandSpec {
        use crate::process::CommandSpec;

        CommandSpec::new(&self.gdb.launch_program)
            .args(self.gdb.launch_args.iter().cloned())
            .args([
                "--batch".to_string(),
                "-n".to_string(),
                "-iex=set auto-solib-add off".to_string(),
                "-iex=set language c".to_string(),
                "-p".to_string(),
                self.identity.pid.to_string(),
                "--eval-command=sharedlibrary libheaptrack_inject".to_string(),
                "--eval-command=call (void) heaptrack_stop()".to_string(),
                "--eval-command=detach".to_string(),
            ])
    }

    fn target_has_our_fifo(&self) -> std::io::Result<bool> {
        let our_fifo = self.fifo.path_str();
        Ok(target_open_heaptrack_fifos(self.identity.pid)?
            .iter()
            .any(|path| path == our_fifo))
    }
}

#[cfg(target_os = "linux")]
fn target_open_heaptrack_fifos(pid: u32) -> std::io::Result<Vec<String>> {
    let mut matches = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        let Ok(entry) = entry else {
            continue;
        };
        if let Ok(target) = std::fs::read_link(entry.path()) {
            let text = target.to_string_lossy();
            if text.ends_with("/heaptrack.fifo") || text.contains("/heaptrack_fifo") {
                matches.push(text.into_owned());
            }
        }
    }
    Ok(matches)
}

#[cfg(target_os = "linux")]
impl AttachHooks for LiveAttachHooks {
    fn inject(&mut self) -> Result<(), String> {
        let existing_fifos = target_open_heaptrack_fifos(self.identity.pid).unwrap_or_default();
        if !existing_fifos.is_empty() {
            return Err(format!(
                "target process {} already has an active heaptrack recording open ({})",
                self.identity.pid,
                existing_fifos.join(", ")
            ));
        }

        let cmd = self.build_gdb_inject_command();
        let (interpret, compressor) = (&mut self.interpret, &mut self.compressor);
        let (interpret_stdout, interpret_stderr) =
            (&mut self.interpret_stdout, &mut self.interpret_stderr);
        let (compressor_stdout, compressor_stderr) =
            (&mut self.compressor_stdout, &mut self.compressor_stderr);
        let gdb_result = run_gdb_command(&cmd, GDB_TIMEOUT, || {
            let _ = interpret.drain_outputs(interpret_stdout, interpret_stderr, MAX_STDERR_BYTES);
            let _ =
                compressor.drain_outputs(compressor_stdout, compressor_stderr, MAX_STDERR_BYTES);
        });
        let (status, stdout, stderr) = match gdb_result {
            Ok(output) => output,
            Err(err) => {
                // If gdb timed out or failed after heaptrack_inject() already
                // opened this session's FIFO, attempt a bounded rollback so the
                // target does not keep writing to a closed FIFO.
                if self.target_has_our_fifo().unwrap_or(false) {
                    self.owns_recording = true;
                    return match self.stop_target() {
                        Ok(()) => Err(format!(
                            "{err}; rolled back target recording with heaptrack_stop()"
                        )),
                        Err(stop_err) => Err(format!(
                            "{err}; heaptrack_inject() opened this session's FIFO and rollback failed: {stop_err}"
                        )),
                    };
                }
                return Err(err);
            }
        };
        let combined = combine_gdb_output(&stdout, &stderr);
        if status != Some(0) || gdb_stderr_indicates_failure(&combined) {
            return Err(format_inject_failure(
                self.identity.pid,
                status,
                &combined,
                self.ptrace_scope,
            ));
        }
        match self.target_has_our_fifo() {
            Ok(true) => {
                self.owns_recording = true;
                // Measure --duration-secs from confirmed injection completion.
                self.started = std::time::Instant::now();
                Ok(())
            }
            Ok(false) | Err(_) if !self.identity.matches_live() => {
                // Target exited right as injection returned; leave
                // owns_recording false so stop_target() is skipped and let
                // wait_for_stop observe TargetExited and flush the FIFO.
                self.started = std::time::Instant::now();
                Ok(())
            }
            Ok(false) => Err(format!(
                "heaptrack_inject() returned in pid {} without opening this session's FIFO ({}); refusing to call heaptrack_stop() so any existing recording is untouched",
                self.identity.pid,
                self.fifo.path_str()
            )),
            Err(err) => Err(format!(
                "could not confirm that pid {} opened this session's heaptrack FIFO ({}): {err}",
                self.identity.pid,
                self.fifo.path_str()
            )),
        }
    }

    fn target_matches_live(&mut self) -> bool {
        self.identity.matches_live()
    }

    fn cancellation_signal(&mut self) -> Option<i32> {
        crate::process::cancellation_signal()
    }

    fn cancellation_repeated(&mut self) -> bool {
        crate::process::cancellation_repeated()
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn poll_pipeline(&mut self) -> std::io::Result<PipelinePoll> {
        self.drain_both()?;
        if self.interpret_status.is_none() {
            self.interpret_status = self.interpret.try_wait()?;
        }
        if self.compressor_status.is_none() {
            self.compressor_status = self.compressor.try_wait()?;
        }
        Ok(PipelinePoll {
            interpret_status: self.interpret_status,
            compressor_status: self.compressor_status,
        })
    }

    fn stop_target(&mut self) -> Result<(), String> {
        if !self.owns_recording {
            return Err(format!(
                "skipped heaptrack_stop() for pid {} because this session did not confirm recording ownership",
                self.identity.pid
            ));
        }
        let cmd = self.build_gdb_stop_command();
        let (interpret, compressor) = (&mut self.interpret, &mut self.compressor);
        let (interpret_stdout, interpret_stderr) =
            (&mut self.interpret_stdout, &mut self.interpret_stderr);
        let (compressor_stdout, compressor_stderr) =
            (&mut self.compressor_stdout, &mut self.compressor_stderr);
        let (status, stdout, stderr) = run_gdb_command(&cmd, GDB_TIMEOUT, || {
            let _ = interpret.drain_outputs(interpret_stdout, interpret_stderr, MAX_STDERR_BYTES);
            let _ =
                compressor.drain_outputs(compressor_stdout, compressor_stderr, MAX_STDERR_BYTES);
        })?;
        let combined = combine_gdb_output(&stdout, &stderr);
        if status != Some(0) || gdb_stderr_indicates_failure(&combined) {
            let detail = combined.trim();
            return Err(if detail.is_empty() {
                format!(
                    "gdb failed to stop heaptrack in pid {} (exit {status:?})",
                    self.identity.pid
                )
            } else {
                format!(
                    "gdb failed to stop heaptrack in pid {} (exit {status:?}): {detail}",
                    self.identity.pid
                )
            });
        }
        self.owns_recording = false;
        Ok(())
    }

    fn close_keepalive(&mut self) {
        self.fifo.close_keepalive();
    }

    fn wait_interpret(&mut self, timeout: Duration) -> std::io::Result<Option<i32>> {
        if let Some(status) = self.interpret_status {
            return Ok(Some(status));
        }
        let status = self.interpret.wait_with_timeout(
            timeout,
            &mut self.interpret_stdout,
            &mut self.interpret_stderr,
            MAX_STDERR_BYTES,
            crate::process::cancellation_repeated,
        )?;
        self.interpret_status = status;
        Ok(status)
    }

    fn wait_compressor(&mut self, timeout: Duration) -> std::io::Result<Option<i32>> {
        if let Some(status) = self.compressor_status {
            return Ok(Some(status));
        }
        let status = self.compressor.wait_with_timeout(
            timeout,
            &mut self.compressor_stdout,
            &mut self.compressor_stderr,
            MAX_STDERR_BYTES,
            crate::process::cancellation_repeated,
        )?;
        self.compressor_status = status;
        Ok(status)
    }

    fn stop_helpers(&mut self) {
        let _ = self.interpret.terminate_now(
            HELPER_STOP_GRACE,
            &mut self.interpret_stdout,
            &mut self.interpret_stderr,
            MAX_STDERR_BYTES,
        );
        let _ = self.compressor.terminate_now(
            HELPER_STOP_GRACE,
            &mut self.compressor_stdout,
            &mut self.compressor_stderr,
            MAX_STDERR_BYTES,
        );
        let _ = self.drain_both();
    }

    fn take_outputs(&mut self) -> (Vec<u8>, Vec<u8>) {
        (
            std::mem::take(&mut self.interpret_stderr),
            std::mem::take(&mut self.compressor_stderr),
        )
    }
}

#[cfg(target_os = "linux")]
impl Drop for LiveAttachHooks {
    fn drop(&mut self) {
        self.fifo.close_keepalive();
    }
}

#[cfg(target_os = "linux")]
type GdbCommandOutput = (Option<i32>, Vec<u8>, Vec<u8>);

#[cfg(target_os = "linux")]
fn run_gdb_command(
    command: &crate::process::CommandSpec,
    timeout: Duration,
    on_poll: impl FnMut(),
) -> Result<GdbCommandOutput, String> {
    use crate::process::{cancellation_repeated, spawn_managed_child};

    let mut child = spawn_managed_child(command, &["DEBUGINFOD_URLS"], None, None)
        .map_err(|err| format!("failed to spawn gdb: {err}"))?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut aborted = false;
    let wait = child.wait_with_timeout_and_poll(
        timeout,
        &mut stdout,
        &mut stderr,
        MAX_STDERR_BYTES,
        || {
            if cancellation_repeated() {
                aborted = true;
                true
            } else {
                false
            }
        },
        on_poll,
    );
    match wait {
        Ok(Some(status)) => Ok((Some(status), stdout, stderr)),
        Ok(None) => {
            let _ = child.terminate_now(
                HELPER_STOP_GRACE,
                &mut stdout,
                &mut stderr,
                MAX_STDERR_BYTES,
            );
            let combined = combine_gdb_output(&stdout, &stderr);
            let detail = combined.trim();
            if aborted {
                Err("gdb aborted by repeated cancellation".to_string())
            } else if detail.is_empty() {
                Err(format!("gdb timed out after {}s", timeout.as_secs()))
            } else {
                Err(format!(
                    "gdb timed out after {}s: {detail}",
                    timeout.as_secs()
                ))
            }
        }
        Err(err) => {
            let _ = child.terminate_now(
                HELPER_STOP_GRACE,
                &mut stdout,
                &mut stderr,
                MAX_STDERR_BYTES,
            );
            Err(format!("failed while waiting for gdb: {err}"))
        }
    }
}

#[cfg(target_os = "linux")]
fn combine_gdb_output(stdout: &[u8], stderr: &[u8]) -> String {
    let stderr_text = String::from_utf8_lossy(stderr);
    let stdout_text = String::from_utf8_lossy(stdout);
    match (stderr_text.trim().is_empty(), stdout_text.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => stderr_text.into_owned(),
        (true, false) => stdout_text.into_owned(),
        (false, false) => format!("{stderr_text}\n{stdout_text}"),
    }
}

#[cfg(target_os = "linux")]
fn format_pipeline_stderr(interpret_stderr: &[u8], compressor_stderr: &[u8]) -> String {
    let interpret = String::from_utf8_lossy(interpret_stderr);
    let compressor = String::from_utf8_lossy(compressor_stderr);
    match (interpret.is_empty(), compressor.is_empty()) {
        (true, true) => String::new(),
        (false, true) => interpret.into_owned(),
        (true, false) => compressor.into_owned(),
        (false, false) => format!(
            "[heaptrack_interpret]\n{}\n[compressor]\n{}",
            interpret.trim_end_matches('\n'),
            compressor
        ),
    }
}

#[cfg(target_os = "linux")]
fn format_tool_errors(
    pipeline_stderr: &str,
    stop_warning: Option<&str>,
    fatal_error: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if !pipeline_stderr.trim().is_empty() {
        parts.push(pipeline_stderr.trim_end_matches('\n').to_owned());
    }
    if let Some(warning) = stop_warning
        && !warning.trim().is_empty()
    {
        parts.push(format!(
            "detach warning: {}",
            warning.trim_end_matches('\n')
        ));
    }
    if let Some(error) = fatal_error
        && !error.trim().is_empty()
    {
        parts.push(error.trim_end_matches('\n').to_owned());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}\n", parts.join("\n"))
    }
}

#[cfg(target_os = "linux")]
fn attach_diagnostics(
    pid: u32,
    stop_reason: StopReason,
    stop_warning: Option<&str>,
) -> Vec<String> {
    let mut diagnostics = vec![
        "heaptrack attach executed".to_string(),
        "runtime attach covers allocations during the attach window only; pre-attach allocations are excluded".to_string(),
        "heaptrack leaves libheaptrack_inject.so loaded in the target process until exit; runtime attach can destabilize the target".to_string(),
    ];
    match stop_reason {
        StopReason::DurationElapsed if stop_warning.is_none() => {
            diagnostics.push("duration limit reached; detached heaptrack cleanly".to_string());
        }
        StopReason::DurationElapsed => {
            diagnostics.push(
                "duration limit reached; heaptrack_stop() did not confirm clean detach".to_string(),
            );
        }
        StopReason::TargetExited => {
            diagnostics.push(format!(
                "target process {pid} exited before --duration-secs elapsed"
            ));
        }
        StopReason::Cancelled(sig) if stop_warning.is_none() => {
            diagnostics.push(format!(
                "attach interrupted by signal {sig}; detached heaptrack and finalized captured data"
            ));
        }
        StopReason::Cancelled(sig) => {
            diagnostics.push(format!(
                "attach interrupted by signal {sig}; heaptrack_stop() did not confirm clean detach (finalized captured data)"
            ));
        }
    }
    if let Some(warning) = stop_warning {
        diagnostics.push(format!("detach warning: {warning}"));
    }
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockHooks {
        inject_result: Result<(), String>,
        stop_result: Result<(), String>,
        live_sequence: Vec<bool>,
        live_index: usize,
        cancel_sequence: Vec<Option<i32>>,
        cancel_index: usize,
        repeat_cancel_at_tick: Option<usize>,
        repeat_cancel_on_stop: bool,
        repeat_cancel_on_wait_interpret: bool,
        poll_sequence: Vec<PipelinePoll>,
        poll_index: usize,
        elapsed: Duration,
        interpret_wait: std::io::Result<Option<i32>>,
        compressor_wait: std::io::Result<Option<i32>>,
        interpret_stderr: Vec<u8>,
        compressor_stderr: Vec<u8>,
        ticks: usize,
        events: Vec<&'static str>,
    }

    impl MockHooks {
        fn new() -> Self {
            Self {
                inject_result: Ok(()),
                stop_result: Ok(()),
                live_sequence: Vec::new(),
                live_index: 0,
                cancel_sequence: Vec::new(),
                cancel_index: 0,
                repeat_cancel_at_tick: None,
                repeat_cancel_on_stop: false,
                repeat_cancel_on_wait_interpret: false,
                poll_sequence: Vec::new(),
                poll_index: 0,
                elapsed: Duration::ZERO,
                interpret_wait: Ok(Some(0)),
                compressor_wait: Ok(Some(0)),
                interpret_stderr: Vec::new(),
                compressor_stderr: Vec::new(),
                ticks: 0,
                events: Vec::new(),
            }
        }
    }

    impl AttachHooks for MockHooks {
        fn inject(&mut self) -> Result<(), String> {
            self.events.push("inject");
            self.inject_result.clone()
        }

        fn target_matches_live(&mut self) -> bool {
            let value = self
                .live_sequence
                .get(self.live_index)
                .copied()
                .unwrap_or(true);
            self.live_index += 1;
            value
        }

        fn cancellation_signal(&mut self) -> Option<i32> {
            let value = self
                .cancel_sequence
                .get(self.cancel_index)
                .copied()
                .unwrap_or(None);
            self.cancel_index += 1;
            value
        }

        fn cancellation_repeated(&mut self) -> bool {
            if self.repeat_cancel_on_stop && self.events.contains(&"stop_target") {
                return true;
            }
            if self.repeat_cancel_on_wait_interpret && self.events.contains(&"close_keepalive") {
                return true;
            }
            self.repeat_cancel_at_tick
                .is_some_and(|tick| self.ticks >= tick)
        }

        fn elapsed(&self) -> Duration {
            self.elapsed
        }

        fn sleep(&mut self, duration: Duration) {
            self.ticks += 1;
            self.elapsed += duration;
        }

        fn poll_pipeline(&mut self) -> std::io::Result<PipelinePoll> {
            let poll = self
                .poll_sequence
                .get(self.poll_index)
                .copied()
                .unwrap_or(PipelinePoll {
                    interpret_status: None,
                    compressor_status: None,
                });
            self.poll_index += 1;
            Ok(poll)
        }

        fn stop_target(&mut self) -> Result<(), String> {
            self.events.push("stop_target");
            self.stop_result.clone()
        }

        fn close_keepalive(&mut self) {
            self.events.push("close_keepalive");
        }

        fn wait_interpret(&mut self, _timeout: Duration) -> std::io::Result<Option<i32>> {
            self.events.push("wait_interpret");
            match &self.interpret_wait {
                Ok(val) => Ok(*val),
                Err(err) => Err(std::io::Error::new(err.kind(), err.to_string())),
            }
        }

        fn wait_compressor(&mut self, _timeout: Duration) -> std::io::Result<Option<i32>> {
            self.events.push("wait_compressor");
            match &self.compressor_wait {
                Ok(val) => Ok(*val),
                Err(err) => Err(std::io::Error::new(err.kind(), err.to_string())),
            }
        }

        fn stop_helpers(&mut self) {
            self.events.push("stop_helpers");
        }

        fn take_outputs(&mut self) -> (Vec<u8>, Vec<u8>) {
            (
                std::mem::take(&mut self.interpret_stderr),
                std::mem::take(&mut self.compressor_stderr),
            )
        }
    }

    fn test_config() -> AttachConfig {
        AttachConfig {
            pid: 4242,
            duration: Duration::from_millis(60),
            poll_interval: Duration::from_millis(20),
            flush_timeout: Duration::from_secs(5),
        }
    }

    #[test]
    fn lifecycle_normal_duration_expiry() {
        let mut hooks = MockHooks::new();
        let outcome = run_attach_lifecycle(&test_config(), &mut hooks).unwrap();
        assert_eq!(outcome.stop_reason, StopReason::DurationElapsed);
        assert_eq!(outcome.stop_warning, None);
        assert_eq!(outcome.interpret_status, Some(0));
        assert_eq!(outcome.compressor_status, Some(0));
        assert_eq!(
            hooks.events,
            vec![
                "inject",
                "stop_target",
                "close_keepalive",
                "wait_interpret",
                "wait_compressor",
            ]
        );
    }

    #[test]
    fn lifecycle_first_cancel_stops_gracefully() {
        let mut hooks = MockHooks::new();
        hooks.cancel_sequence = vec![None, None, Some(2)];
        let outcome = run_attach_lifecycle(&test_config(), &mut hooks).unwrap();
        assert_eq!(outcome.stop_reason, StopReason::Cancelled(2));
        assert_eq!(
            hooks.events,
            vec![
                "inject",
                "stop_target",
                "close_keepalive",
                "wait_interpret",
                "wait_compressor",
            ]
        );
    }

    #[test]
    fn lifecycle_repeated_cancel_during_wait_skips_stop_target() {
        let mut hooks = MockHooks::new();
        hooks.repeat_cancel_at_tick = Some(1);
        let err = run_attach_lifecycle(&test_config(), &mut hooks).unwrap_err();
        assert!(err.message.contains("repeated cancellation"));
        assert!(!hooks.events.contains(&"stop_target"));
        assert_eq!(
            hooks.events,
            vec!["inject", "close_keepalive", "stop_helpers"]
        );
    }

    #[test]
    fn lifecycle_repeated_cancel_during_flush_aborts() {
        let mut hooks = MockHooks::new();
        hooks.repeat_cancel_on_wait_interpret = true;
        hooks.interpret_wait = Ok(None);
        let err = run_attach_lifecycle(&test_config(), &mut hooks).unwrap_err();
        assert!(err.message.contains("repeated cancellation"));
        assert_eq!(
            hooks.events,
            vec![
                "inject",
                "stop_target",
                "close_keepalive",
                "wait_interpret",
                "close_keepalive",
                "stop_helpers",
            ]
        );
    }

    #[test]
    fn lifecycle_early_target_exit_skips_stop_target() {
        let mut hooks = MockHooks::new();
        hooks.live_sequence = vec![true, true, false];
        let outcome = run_attach_lifecycle(&test_config(), &mut hooks).unwrap();
        assert_eq!(outcome.stop_reason, StopReason::TargetExited);
        assert!(!hooks.events.contains(&"stop_target"));
        assert_eq!(
            hooks.events,
            vec![
                "inject",
                "close_keepalive",
                "wait_interpret",
                "wait_compressor",
            ]
        );
    }

    #[test]
    fn lifecycle_inject_failure_cleans_up_pipeline() {
        let mut hooks = MockHooks::new();
        hooks.inject_result = Err("inject boom".to_string());
        let err = run_attach_lifecycle(&test_config(), &mut hooks).unwrap_err();
        assert_eq!(err.message, "inject boom");
        assert_eq!(
            hooks.events,
            vec!["inject", "close_keepalive", "stop_helpers"]
        );
    }

    #[test]
    fn lifecycle_stop_failure_preserves_warning_and_flushes() {
        let mut hooks = MockHooks::new();
        hooks.stop_result = Err("stop warning text".to_string());
        let outcome = run_attach_lifecycle(&test_config(), &mut hooks).unwrap();
        assert_eq!(outcome.stop_warning.as_deref(), Some("stop warning text"));
        assert_eq!(
            hooks.events,
            vec![
                "inject",
                "stop_target",
                "close_keepalive",
                "wait_interpret",
                "wait_compressor",
            ]
        );
    }

    #[test]
    fn lifecycle_compressor_nonzero_returns_error() {
        let mut hooks = MockHooks::new();
        hooks.compressor_wait = Ok(Some(1));
        hooks.compressor_stderr = b"disk full\n".to_vec();
        let err = run_attach_lifecycle(&test_config(), &mut hooks).unwrap_err();
        assert!(err.message.contains("compressor exited with status 1"));
        assert_eq!(err.compressor_stderr, b"disk full\n");
        assert!(hooks.events.contains(&"stop_helpers"));
    }

    #[test]
    fn lifecycle_interpret_flush_timeout_returns_error() {
        let mut hooks = MockHooks::new();
        hooks.interpret_wait = Ok(None);
        let err = run_attach_lifecycle(&test_config(), &mut hooks).unwrap_err();
        assert!(err.message.contains("did not finish"));
        assert!(hooks.events.contains(&"stop_helpers"));
    }

    #[test]
    fn lifecycle_premature_pipeline_death_stops_live_target() {
        let mut hooks = MockHooks::new();
        hooks.poll_sequence = vec![
            PipelinePoll {
                interpret_status: None,
                compressor_status: None,
            },
            PipelinePoll {
                interpret_status: Some(2),
                compressor_status: None,
            },
        ];
        let err = run_attach_lifecycle(&test_config(), &mut hooks).unwrap_err();
        assert!(err.message.contains("prematurely"));
        assert_eq!(
            hooks.events,
            vec!["inject", "stop_target", "close_keepalive", "stop_helpers"]
        );
    }

    #[test]
    fn gdb_stderr_detection_matches_known_errors() {
        assert!(gdb_stderr_indicates_failure(
            "No symbol \"heaptrack_inject\" in current context."
        ));
        assert!(gdb_stderr_indicates_failure(
            "Could not attach to process. Operation not permitted"
        ));
        assert!(gdb_stderr_indicates_failure(
            "You can't do that without a process to debug."
        ));
        assert!(!gdb_stderr_indicates_failure(
            "[Inferior 1 (process 1234) detached]"
        ));
    }

    #[test]
    fn inject_failure_appends_ptrace_scope_hint() {
        let msg = format_inject_failure(1234, Some(1), "ptrace: Operation not permitted", Some(1));
        assert!(msg.contains("/proc/sys/kernel/yama/ptrace_scope"));
        assert!(msg.contains("CAP_SYS_PTRACE"));

        let no_hint = format_inject_failure(1234, Some(1), "No symbol table", Some(1));
        assert!(!no_hint.contains("ptrace_scope"));

        let esrch = format_inject_failure(
            1234,
            Some(1),
            "Could not attach to process. ptrace: No such process",
            Some(1),
        );
        assert!(!esrch.contains("ptrace_scope"));

        let scope_zero =
            format_inject_failure(1234, Some(1), "ptrace: Operation not permitted", Some(0));
        assert!(!scope_zero.contains("ptrace_scope"));
    }

    #[test]
    fn escape_c_string_escapes_special_chars() {
        assert_eq!(
            escape_c_string("/tmp/a\"b\\c\nd\re\tf"),
            "/tmp/a\\\"b\\\\c\\nd\\re\\tf"
        );
    }

    #[test]
    fn validate_dlopen_expr_accepts_single_line_and_rejects_control_chars() {
        let expr = "dlmopen(0x0, \"/nix/store/x/libheaptrack_inject.so\", 0x2)\n";
        assert_eq!(
            validate_dlopen_expr(expr).unwrap(),
            "dlmopen(0x0, \"/nix/store/x/libheaptrack_inject.so\", 0x2)"
        );
        assert!(validate_dlopen_expr("   \n  ").is_err());
        assert!(validate_dlopen_expr("line1\nline2").is_err());
        assert!(validate_dlopen_expr("bad\0expr").is_err());
    }

    #[test]
    fn heaptrack_asset_paths_derive_from_bin_dir() {
        let assets = heaptrack_asset_paths(Path::new("/nix/store/abc-heaptrack/bin/heaptrack"))
            .expect("derived paths");
        assert_eq!(
            assets.env_checker,
            PathBuf::from("/nix/store/abc-heaptrack/lib/heaptrack/libexec/heaptrack_env")
        );
        assert_eq!(
            assets.interpreter,
            PathBuf::from("/nix/store/abc-heaptrack/lib/heaptrack/libexec/heaptrack_interpret")
        );
        assert_eq!(
            assets.inject_lib,
            PathBuf::from("/nix/store/abc-heaptrack/lib/heaptrack/libheaptrack_inject.so")
        );
    }
}
