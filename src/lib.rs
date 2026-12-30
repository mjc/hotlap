pub mod analysis;
pub mod artifacts;
pub mod backends;
pub mod beam;
pub mod benchmarks;
pub mod capture;
pub mod cargo_cli;
pub mod cli;
pub mod flamegraph;
pub mod folded;
pub mod manifest;
pub mod output;
pub mod parsers;
pub mod perfdata;
pub mod platform;
pub mod process;
pub mod scale;
pub mod summary;
pub mod symbols;
pub mod tools;

use artifacts::ArtifactLayout;
use backends::heaptrack::HeaptrackBackend;
use backends::linux_perf::LinuxPerfBackend;
use backends::macos_xctrace::{MacosXctraceBackend, fold_cpu};
use backends::offcpu::{OffcpuBackend, OffcpuMethod};
use backends::strace::StraceBackend;
use backends::{ProfileRequest, ProfilerBackend};
use clap::Parser;
use cli::{
    AnalyzeFlamegraphArgs, AnalyzePerfdataArgs, Cli, CliCommand, FlamegraphAnalysisMode,
    FlamegraphReportArgs, FlamegraphReportCommand, ParseBeamCommand, ParseCommand,
    ParseFlamegraphCommand, ParseHstlCommand, ParsePerfCommand, PlumbingCommand,
};
use flamegraph::analysis::{
    FlamegraphCategory, FlamegraphDelta, FlamegraphEntry, diff_flamegraphs, parse_category_rules,
    parse_report_lane_with_metadata, search_entries, top_entries,
};
use flamegraph::{BuiltinFlamegraphRenderer, FlamegraphRenderer, FlamegraphRequest};
pub use output::{CliOutput, write_cli_output};
use perfdata::analysis::{PerfdataAnalysis, analyze_perfdata_file};
use perfdata::fold::{
    FoldOptions, fold_perfdata_file, write_folded_perfdata_file_with_options,
    write_folded_perfdata_file_with_symbols, write_inferno_perf_script_file_with_options,
    write_inferno_perf_script_file_with_symbols,
};
use process::{CancellationScope, CommandRunner, RealCommandRunner};
use summary::threads::{render_folded_stack_summary_text, summarize_folded_stacks};
use symbols::{SymbolizerKind, perf_symbol_resolver_for_current_home_with_symbolizer};

/// Returns whether `--json` appears before `--` in raw CLI arguments.
#[must_use]
pub fn raw_args_request_json<I, T>(args: I) -> bool
where
    I: IntoIterator<Item = T>,
    T: AsRef<std::ffi::OsStr>,
{
    for arg in args {
        let arg = arg.as_ref();
        if arg == "--" {
            break;
        }
        if arg == "--json" {
            return true;
        }
    }
    false
}

/// Formats a CLI error as a single-line JSON failure envelope.
#[must_use]
pub fn json_error_envelope(error: impl std::fmt::Display) -> String {
    let message = error.to_string();
    let reason = output::ErrorReason::from_message(&message);
    render_json_error(&message, reason, reason.default_stage(), 1)
}

/// Formats a CLI error as a JSON failure envelope with an explicit stage and
/// exit status.
#[must_use]
pub fn json_error_envelope_for(
    error: &(dyn std::error::Error + 'static),
    stage: output::ErrorStage,
    exit_code: u8,
) -> String {
    render_json_error(
        &error.to_string(),
        output::ErrorReason::from_error(error),
        stage,
        exit_code,
    )
}

fn render_json_error(
    message: &str,
    reason: output::ErrorReason,
    stage: output::ErrorStage,
    exit_code: u8,
) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "status": "failed",
            "error": beam::detect::redact_diagnostic(message),
            "reason": reason.as_str(),
            "stage": stage.as_str(),
            "exit_code": exit_code,
        })
    )
}

/// Converts Clap help, version, or usage errors into normal CLI output.
#[must_use]
pub fn cli_parse_output(error: &clap::Error) -> CliOutput {
    let text = error.to_string();
    if error.use_stderr() {
        // Clap's documented usage-error status is 2; help and version use 0.
        CliOutput {
            stderr: beam::detect::redact_lines(&text),
            exit_code: 2,
            ..CliOutput::default()
        }
    } else {
        CliOutput {
            stdout: text,
            ..CliOutput::default()
        }
    }
}

/// Parses command-line arguments and runs the requested Hot Lap command.
///
/// # Errors
///
/// Returns an error when command execution, artifact I/O, or input parsing
/// fails.
pub fn run_cli<I, T>(args: I) -> backends::BackendResult<CliOutput>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let _cancellation = CancellationScope::enter()?;
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => return Ok(cli_parse_output(&error)),
    };
    run_parsed_cli(cli)
}

/// Runs the CLI with streaming perf text and folded output.
/// Returns the command's exit code after writing and flushing its output.
///
/// # Errors
///
/// Returns an error when parsing, resolution, or writing fails.
pub fn run_cli_to_writers<I, T>(
    args: I,
    mut stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> backends::BackendResult<u8>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cancellation = CancellationScope::enter()?;
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            let mut output = cli_parse_output(&error);
            if error.use_stderr() && raw_args_request_json(&args) {
                output.stdout =
                    json_error_envelope_for(&error, output::ErrorStage::CliParse, output.exit_code);
            }
            let mut stream = output::PipeWriter::new(&mut stdout);
            let written = write_cli_output(&output, &mut stream, &mut stderr)
                .and_then(|()| std::io::Write::flush(&mut stream))
                .and_then(|()| std::io::Write::flush(&mut stderr));
            if let Some(exit_code) = cancellation.exit_code() {
                return Ok(exit_code);
            }
            if !stream.broken_pipe() {
                written?;
            }
            return Ok(output.exit_code);
        }
    };
    let runner = RealCommandRunner::default();
    let json_output = cli.command.requests_json();
    let stage_hint = stage_for_command(&cli.command);
    let mut stream = output::PipeWriter::new(&mut stdout);
    let result = match cli.command {
        CliCommand::Plumbing {
            command: PlumbingCommand::Fold(command),
        } if command.xctrace_pid.is_none() => write_perfdata_for_cli(
            &command.input,
            FoldOptions {
                count_periods: command.count_periods_enabled(),
                inline: command.inline_frames.enabled(),
            },
            command.symbols,
            command.symbolizer,
            &runner,
            PerfdataOutput::Folded,
            &mut stream,
        )
        .map(|()| 0),
        CliCommand::Plumbing {
            command: PlumbingCommand::PerfScript(command),
        } => write_perfdata_for_cli(
            &command.input,
            FoldOptions {
                count_periods: true,
                inline: command.inline_frames.enabled(),
            },
            command.symbols,
            command.symbolizer,
            &runner,
            PerfdataOutput::PerfScript,
            &mut stream,
        )
        .map(|()| 0),
        command => match run_parsed_cli(Cli { command }) {
            Ok(output) => write_cli_output(&output, &mut stream, &mut stderr)
                .map(|()| output.exit_code)
                .map_err(Into::into),
            Err(error) => {
                let stage = runtime_error_stage(stage_hint, &*error);
                if json_output
                    && let Err(write_error) = std::io::Write::write_all(
                        &mut stream,
                        json_error_envelope_for(&*error, stage, 1).as_bytes(),
                    )
                    && write_error.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(write_error.into());
                }
                if output::find_error_stage(&*error).is_none() {
                    Err(Box::new(output::StageError::with_source(stage, error))
                        as Box<dyn std::error::Error + Send + Sync>)
                } else {
                    Err(error)
                }
            }
        },
    };
    if stream.broken_pipe() {
        return Ok(cancellation
            .exit_code()
            .unwrap_or_else(|| result.unwrap_or(0)));
    }
    // Flush even on a parse error: samples already delivered are valid text.
    let flushed = std::io::Write::flush(&mut stream);
    if stream.broken_pipe() {
        return Ok(cancellation
            .exit_code()
            .unwrap_or_else(|| result.unwrap_or(0)));
    }
    flushed?;
    if let Some(exit_code) = cancellation.exit_code() {
        return Ok(exit_code);
    }
    result
}

fn stage_for_command(command: &CliCommand) -> output::ErrorStage {
    match command {
        CliCommand::Analyze(_) => output::ErrorStage::Analyze,
        CliCommand::Plumbing { .. } => output::ErrorStage::Plumbing,
        CliCommand::Memory(_)
        | CliCommand::Cpu(_)
        | CliCommand::Offcpu(_)
        | CliCommand::Latency(_)
        | CliCommand::Async(_)
        | CliCommand::Profile(_)
        | CliCommand::Scale(_) => output::ErrorStage::Capture,
    }
}

fn runtime_error_stage(
    command_stage: output::ErrorStage,
    error: &(dyn std::error::Error + 'static),
) -> output::ErrorStage {
    if let Some(stage) = output::find_error_stage(error) {
        return stage;
    }
    if command_stage == output::ErrorStage::Capture {
        match output::ErrorReason::from_error(error) {
            output::ErrorReason::MissingTool
            | output::ErrorReason::PermissionDenied
            | output::ErrorReason::UnsupportedOption
            | output::ErrorReason::InvalidArgument
            | output::ErrorReason::MissingInput => output::ErrorStage::Preflight,
            output::ErrorReason::InvalidData
            | output::ErrorReason::IncompatibleComparison
            | output::ErrorReason::Interrupted
            | output::ErrorReason::WorkloadFailed
            | output::ErrorReason::IoError
            | output::ErrorReason::InternalError => output::ErrorStage::Capture,
        }
    } else {
        command_stage
    }
}

/// Parses cargo-subcommand arguments and runs the requested Hot Lap profile.
///
/// # Errors
///
/// Returns an error when cargo target resolution, command execution, artifact
/// I/O, or input parsing fails.
pub fn run_cargo_cli<I, T>(args: I) -> backends::BackendResult<CliOutput>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let _cancellation = CancellationScope::enter()?;
    let cli = match cargo_cli::CargoCli::try_parse_from(cargo_cli::normalize_cargo_args(args)) {
        Ok(cli) => cli,
        Err(error) => return Ok(cli_parse_output(&error)),
    };
    run_parsed_cargo_cli(cli)
}

/// Runs a parsed CLI command with the real process runner.
///
/// # Errors
///
/// Returns an error when command execution, artifact I/O, or input parsing
/// fails.
pub fn run_parsed_cli(cli: Cli) -> backends::BackendResult<CliOutput> {
    let cancellation = CancellationScope::enter()?;
    let runner = RealCommandRunner::default();
    let mut output = run_parsed_cli_with_runner(cli, &runner)?;
    output.exit_code = cancellation.exit_code().unwrap_or(output.exit_code);
    Ok(output)
}

/// Runs a parsed cargo-subcommand command with the real process runner.
///
/// # Errors
///
/// Returns an error when cargo target resolution, command execution, artifact
/// I/O, or input parsing fails.
pub fn run_parsed_cargo_cli(cli: cargo_cli::CargoCli) -> backends::BackendResult<CliOutput> {
    let cancellation = CancellationScope::enter()?;
    let runner = RealCommandRunner::default();
    let mut output = run_parsed_cargo_cli_with_runner(cli, &runner)?;
    output.exit_code = cancellation.exit_code().unwrap_or(output.exit_code);
    Ok(output)
}

/// Runs a parsed CLI command with an injected process runner.
///
/// # Errors
///
/// Returns an error when command execution, artifact I/O, or input parsing
/// fails.
pub fn run_parsed_cli_with_runner<R>(cli: Cli, runner: &R) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
{
    run_parsed_cli_with_runner_and_renderer(cli, runner, BuiltinFlamegraphRenderer)
}

/// Runs a parsed CLI command with an injected process runner and explicit
/// platform routing.
///
/// # Errors
///
/// Returns an error when command execution, artifact I/O, or input parsing
/// fails.
pub fn run_parsed_cli_with_runner_on_platform<R>(
    cli: Cli,
    runner: &R,
    platform: &str,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
{
    run_parsed_cli_with_runner_and_renderer_on_platform(
        cli,
        runner,
        BuiltinFlamegraphRenderer,
        platform,
    )
}

/// Runs a parsed cargo-subcommand command with an injected process runner and
/// explicit platform routing.
///
/// # Errors
///
/// Returns an error when cargo target resolution, command execution, artifact
/// I/O, or input parsing fails.
pub fn run_parsed_cargo_cli_with_runner_on_platform<R>(
    cli: cargo_cli::CargoCli,
    runner: &R,
    platform: &str,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
{
    run_parsed_cargo_cli_with_runner_and_renderer_on_platform(
        cli,
        runner,
        BuiltinFlamegraphRenderer,
        platform,
    )
}

/// Runs a parsed cargo-subcommand command with an injected process runner.
///
/// # Errors
///
/// Returns an error when cargo target resolution, command execution, artifact
/// I/O, or input parsing fails.
pub fn run_parsed_cargo_cli_with_runner<R>(
    cli: cargo_cli::CargoCli,
    runner: &R,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
{
    run_parsed_cargo_cli_with_runner_and_renderer(cli, runner, BuiltinFlamegraphRenderer)
}

/// Runs a parsed CLI command with injected process and flamegraph renderers.
///
/// # Errors
///
/// Returns an error when command execution, artifact I/O, rendering, or input
/// parsing fails.
pub fn run_parsed_cli_with_runner_and_renderer<R, F>(
    cli: Cli,
    runner: &R,
    flamegraph_renderer: F,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    run_parsed_cli_with_runner_and_renderer_on_platform(
        cli,
        runner,
        flamegraph_renderer,
        std::env::consts::OS,
    )
}

/// Runs a parsed cargo-subcommand command with injected process and flamegraph
/// renderers.
///
/// # Errors
///
/// Returns an error when cargo target resolution, command execution, artifact
/// I/O, rendering, or input parsing fails.
pub fn run_parsed_cargo_cli_with_runner_and_renderer<R, F>(
    cli: cargo_cli::CargoCli,
    runner: &R,
    flamegraph_renderer: F,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    run_parsed_cargo_cli_with_runner_and_renderer_on_platform(
        cli,
        runner,
        flamegraph_renderer,
        std::env::consts::OS,
    )
}

/// Runs a parsed CLI command with injected dependencies and platform routing.
///
/// # Errors
///
/// Returns an error when command execution, artifact I/O, rendering, or input
/// parsing fails.
pub fn run_parsed_cli_with_runner_and_renderer_on_platform<R, F>(
    cli: Cli,
    runner: &R,
    flamegraph_renderer: F,
    platform: &str,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    if let Some(invocation) = cli.command.profile_invocation() {
        return run_profile_invocation(invocation, runner, flamegraph_renderer, platform);
    }

    run_non_profile_command(cli.command, runner, &flamegraph_renderer)
}

/// Runs a parsed cargo-subcommand command with injected dependencies and
/// platform routing.
///
/// # Errors
///
/// Returns an error when cargo target resolution, command execution, artifact
/// I/O, rendering, or input parsing fails.
pub fn run_parsed_cargo_cli_with_runner_and_renderer_on_platform<R, F>(
    cli: cargo_cli::CargoCli,
    runner: &R,
    flamegraph_renderer: F,
    platform: &str,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    let hotlap_command = cli.command.hotlap_command();
    let attach_only = hotlap_command.is_attach_only();
    let preview = hotlap_command.preview_profile_invocation();
    backends::capabilities::validate_static_invocation(
        &preview,
        platform,
        backends::capabilities::ValidationMode::CargoPreBuild { attach_only },
    )?;
    let invocation = hotlap_command.into_profile_invocation(runner)?;
    run_profile_invocation(invocation, runner, flamegraph_renderer, platform)
}

pub(crate) fn run_profile_invocation<R, F>(
    invocation: cli::ProfileInvocation,
    runner: &R,
    flamegraph_renderer: F,
    platform: &str,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    let out_dir = invocation
        .out
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("hotlap-runs/latest"));
    backends::capabilities::validate_static_invocation(
        &invocation,
        platform,
        backends::capabilities::ValidationMode::Direct,
    )?;
    let offcpu_method = if invocation.kind == cli::ProfileKind::Offcpu && platform == "linux" {
        Some(select_linux_offcpu_method(
            invocation.offcpu_method,
            runner,
        )?)
    } else {
        None
    };
    let mut request = ProfileRequest {
        kind: invocation.kind,
        command: invocation.command,
        out_dir,
        name: invocation.name,
        json: invocation.json,
        symbols: invocation.symbols,
        symbolizer: invocation.symbolizer,
        frequency: invocation.frequency,
        event: invocation.event,
        call_graph: invocation.call_graph,
        pid: invocation.pid,
        tids: invocation.tids,
        threads_of_pid: invocation.threads_of_pid,
        duration_secs: invocation.duration_secs,
        offcpu_method,
        async_backend: invocation.async_backend,
        tokio_console_addr: invocation.tokio_console_addr,
    };
    let attach = request
        .pid
        .or(request.threads_of_pid)
        .and_then(beam::detect::AttachIdentity::observe);
    if let Some(path) = &invocation.beam_sidecar {
        beam::sidecar_join::preflight_destination(
            path,
            request.kind,
            !request.command.is_empty() || attach.is_some(),
        )?;
    }
    let mut result = match request.kind {
        cli::ProfileKind::Cpu if platform == "linux" => {
            LinuxPerfBackend::with_renderer(runner, flamegraph_renderer).profile(&request)?
        }
        cli::ProfileKind::Cpu | cli::ProfileKind::Latency | cli::ProfileKind::Offcpu
            if platform == "macos" =>
        {
            MacosXctraceBackend::new(runner).profile(&request)?
        }
        cli::ProfileKind::Latency if platform == "linux" => {
            StraceBackend::new(runner).profile(&request)?
        }
        cli::ProfileKind::Memory if platform == "macos" => {
            backends::macos_heap::MacosHeapBackend(runner).profile(&request)?
        }
        cli::ProfileKind::Memory if platform == "linux" => {
            HeaptrackBackend::new(runner).profile(&request)?
        }
        cli::ProfileKind::Offcpu if platform == "linux" => {
            OffcpuBackend::new(runner).profile(&request)?
        }
        cli::ProfileKind::Async => dispatch_async_profile(
            &mut request,
            invocation.offcpu_method,
            invocation.with_os_threads,
            runner,
            platform,
        )?,
        kind => {
            return Err(format!(
                "{} profiling is not supported on {platform}",
                backends::capabilities::profile_kind_name(kind)
            )
            .into());
        }
    };
    record_runtime_scope(
        &mut result,
        &request,
        attach.as_ref(),
        invocation.beam_sidecar.as_deref(),
    )?;
    render_profile_result(&request, &result)
}

fn render_profile_result(
    request: &ProfileRequest,
    result: &backends::ProfileResult,
) -> backends::BackendResult<CliOutput> {
    let exit_code = result.completion.exit_code()?;
    let stderr = if request.json {
        String::new()
    } else {
        completion_summary(request, result, exit_code)
    };
    Ok(CliOutput {
        stdout: if request.json {
            format!("{}\n", serde_json::to_string_pretty(&result.manifest)?)
        } else {
            String::new()
        },
        stderr,
        exit_code,
    })
}

fn record_runtime_scope(
    result: &mut backends::ProfileResult,
    request: &ProfileRequest,
    before: Option<&beam::detect::AttachIdentity>,
    sidecar: Option<&std::path::Path>,
) -> backends::BackendResult<()> {
    if let Some(path) = sidecar {
        let verified = before.and_then(|identity| {
            let pid = request.pid.or(request.threads_of_pid)?;
            (beam::detect::AttachIdentity::observe(pid).as_ref() == Some(identity)).then_some(pid)
        });
        let note = beam::sidecar_join::join_after_recording(path, result, verified)
            .unwrap_or_else(|error| format!("BEAM sidecar evidence unavailable. {error}"));
        return save_runtime_note(result, note);
    }
    let note = if let Some(before) = before {
        let after = request
            .pid
            .or(request.threads_of_pid)
            .and_then(beam::detect::AttachIdentity::observe);
        before.evidence(after.as_ref())
    } else if beam::detect::classify_launch_hint(&request.command).is_some()
        || request
            .command
            .first()
            .is_some_and(|cmd| beam::detect::is_beam_image(cmd))
    {
        let scope = match request.kind {
            cli::ProfileKind::Memory => {
                "Native heap measurements exclude VM allocator and GC breakdowns."
            }
            cli::ProfileKind::Cpu => "Native CPU weights do not measure BEAM reductions.",
            cli::ProfileKind::Offcpu | cli::ProfileKind::Async => {
                "OS thread waits do not establish logical process queue delay."
            }
            cli::ProfileKind::Latency => {
                "Syscall latency does not establish request or mailbox latency."
            }
        };
        let label = if beam::detect::classify_launch_hint(&request.command).is_some() {
            "BEAM launcher hint matched (unconfirmed; no emulator image verified)."
        } else {
            "BEAM emulator image name matched (unconfirmed unless runtime identity is verified)."
        };
        format!("{label} {scope} Use a consenting local exporter for logical process evidence.")
    } else {
        return Ok(());
    };
    save_runtime_note(result, note)
}

fn save_runtime_note(
    result: &mut backends::ProfileResult,
    note: String,
) -> backends::BackendResult<()> {
    result.manifest.diagnostics.push(note.clone());
    let mut capture = capture::CaptureRecord::read_from_path(&result.layout.capture_json())?;
    capture.diagnostics.push(note);
    capture.publish_manifest_and_capture(&result.layout, &mut result.manifest)?;
    Ok(())
}

fn completion_summary(
    request: &ProfileRequest,
    result: &backends::ProfileResult,
    exit_code: u8,
) -> String {
    let layout = &result.layout;
    let lane = [
        ("tasks_busy", layout.stacks_tasks_busy_folded()),
        ("tasks_scheduled", layout.stacks_tasks_scheduled_folded()),
        ("stitched_os_threads", layout.stacks_stitched_folded()),
    ]
    .into_iter()
    .find(|(_, path)| path.is_file())
    .map(|(id, _)| id.to_owned());
    let mut summary = output::CompletionSummary {
        kind: backends::capabilities::profile_kind_name(request.kind).to_owned(),
        backend: backend_label(result.manifest.actual_backend).to_owned(),
        artifact_dir: layout.root().to_path_buf(),
        exit_code,
        workload_outcome: Some(result.completion.workload),
        duration_limited: result.completion.workload == backends::WorkloadOutcome::DurationLimited,
        duration_secs: (request.duration_secs > 0).then_some(request.duration_secs),
        loss_reported: loss_reported(layout),
        flamegraph_available: layout.stacks_folded().is_file() || layout.flamegraph_svg().is_file(),
        lane,
    }
    .render();
    for note in result
        .manifest
        .diagnostics
        .iter()
        .filter(|line| line.starts_with("BEAM "))
    {
        summary.push_str(note);
        summary.push('\n');
    }
    summary
}

const fn backend_label(backend: manifest::BackendName) -> &'static str {
    match backend {
        manifest::BackendName::Fake => "fake",
        manifest::BackendName::LinuxPerf => "linux_perf",
        manifest::BackendName::MacosXctrace => "macos_xctrace",
        manifest::BackendName::MacosMallocHistory => "macos_malloc_history",
        manifest::BackendName::Heaptrack => "heaptrack",
        manifest::BackendName::Strace => "strace",
        manifest::BackendName::Offcpu => "offcpu",
        manifest::BackendName::Hstl => "hstl",
        manifest::BackendName::TokioConsole => "tokio_console",
    }
}

/// Reports loss-counter presence without summing overlapping counters.
fn loss_reported(layout: &ArtifactLayout) -> bool {
    let summary_loss = std::fs::read_to_string(layout.summary_json())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|value| {
            [
                "lost_records",
                "lost_samples",
                "dropped_samples",
                "dropped_events",
            ]
            .iter()
            .any(|key| {
                value
                    .get(*key)
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|count| count > 0)
            })
        });
    let capture_loss =
        capture::CaptureRecord::read_from_path(&layout.capture_json()).is_ok_and(|record| {
            record.series.iter().any(|series| {
                series
                    .coverage
                    .dropped_records
                    .is_some_and(|dropped| dropped > 0)
            })
        });
    summary_loss || capture_loss
}

fn dispatch_async_profile(
    request: &mut ProfileRequest,
    offcpu_choice: Option<cli::OffcpuChoice>,
    with_os_threads: bool,
    runner: &impl CommandRunner,
    platform: &str,
) -> backends::BackendResult<backends::ProfileResult> {
    if with_os_threads {
        return run_dual_async_profile(request, offcpu_choice, runner, platform);
    }
    let choice = request
        .async_backend
        .unwrap_or(cli::AsyncBackendChoice::Auto);
    let mut fallback_reason = None;
    let mut result = match choice {
        cli::AsyncBackendChoice::OsThreads => {
            run_async_os_threads(request, offcpu_choice, runner, platform)?
        }
        cli::AsyncBackendChoice::Auto => {
            let (res, reason) = dispatch_auto_async(request, offcpu_choice, runner, platform)?;
            fallback_reason = reason;
            res
        }
        explicit @ (cli::AsyncBackendChoice::Hstl | cli::AsyncBackendChoice::TokioConsole) => {
            if offcpu_choice.is_some() {
                let name = match explicit {
                    cli::AsyncBackendChoice::Hstl => "hstl",
                    _ => "tokio-console",
                };
                return Err(format!(
                    "--offcpu-method cannot be combined with --async-backend {name}"
                )
                .into());
            }
            if explicit == cli::AsyncBackendChoice::Hstl {
                backends::hstl::HstlBackend.collect_with_runner(request, runner)?
            } else if let Some(collector) = backends::async_collectors()
                .iter()
                .find(|collector| collector.backend_choice() == explicit)
            {
                collector.collect(request)?
            } else {
                return Err(
                    "tokio-console profiling requires building hotlap with `--features tokio-console`; install with `cargo install hotlap --features tokio-console` or pass `--async-backend hstl` / `--async-backend os-threads`"
                        .into(),
                );
            }
        }
    };
    if let Some(reason) = fallback_reason {
        result
            .manifest
            .diagnostics
            .push(format!("fallback: {reason}"));
        result.manifest.fallback_reason = Some(reason);
        let mut record = match capture::CaptureRecord::read_from_path(&result.layout.capture_json())
        {
            Ok(existing) => existing,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                capture::CaptureRecord::from_legacy_manifest(&result.manifest)
            }
            Err(error) => return Err(error.into()),
        };
        record.diagnostics.clone_from(&result.manifest.diagnostics);
        record.legacy_manifest = Some(result.manifest.clone());
        record.publish_manifest_and_capture(&result.layout, &mut result.manifest)?;
    }
    Ok(result)
}

fn dispatch_auto_async(
    request: &mut ProfileRequest,
    offcpu_choice: Option<cli::OffcpuChoice>,
    runner: &impl CommandRunner,
    platform: &str,
) -> backends::BackendResult<(backends::ProfileResult, Option<String>)> {
    if let Some(raw_addr) = request.tokio_console_addr.as_deref() {
        let endpoint = backends::async_runtime::AsyncEndpoint::parse(raw_addr)?;
        if !request.command.is_empty()
            && matches!(
                endpoint,
                backends::async_runtime::AsyncEndpoint::UnixSocket(_)
            )
        {
            return Err(
                "Unix socket endpoints are supported for attach mode only; use http://host:port when launching a command"
                    .into(),
            );
        }
    }
    if offcpu_choice.is_some() && request.tokio_console_addr.is_none() {
        let reason =
            "explicit --offcpu-method requested; using OS worker-thread profiling".to_owned();
        let res = run_async_os_threads(request, offcpu_choice, runner, platform)?;
        return Ok((res, Some(reason)));
    }
    let mut selected = None;
    let mut unavailable_reasons = Vec::new();
    for collector in backends::async_collectors() {
        // `hstl` requires explicit opt-in (`--async-backend hstl`) so uninstrumented
        // apps continue falling back to OS worker-thread profiling in `auto` mode.
        if collector.backend_choice() == cli::AsyncBackendChoice::Hstl {
            continue;
        }
        match collector.probe(request) {
            backends::async_runtime::AsyncProbeResult::Available { .. } => {
                selected = Some(*collector);
                break;
            }
            backends::async_runtime::AsyncProbeResult::Unavailable { reason, .. } => {
                unavailable_reasons.push(reason);
            }
        }
    }
    if let Some(collector) = selected {
        if offcpu_choice.is_some() {
            return Err(format!(
                "--offcpu-method cannot be combined with {} async profiling",
                collector.runtime().as_str()
            )
            .into());
        }
        return Ok((collector.collect(request)?, None));
    }
    let reason = if unavailable_reasons.is_empty() {
        match backends::async_runtime::probe_tokio_console(request) {
            backends::async_runtime::AsyncProbeResult::Available { .. } => {
                "hotlap built without `tokio-console` feature".to_owned()
            }
            backends::async_runtime::AsyncProbeResult::Unavailable { reason, .. } => reason,
        }
    } else {
        unavailable_reasons.join("; ")
    };
    let full_reason = format!("{reason}; using OS worker-thread profiling");
    let res = run_async_os_threads(request, offcpu_choice, runner, platform)?;
    Ok((res, Some(full_reason)))
}

fn run_dual_async_profile(
    request: &mut ProfileRequest,
    offcpu_choice: Option<cli::OffcpuChoice>,
    runner: &impl CommandRunner,
    platform: &str,
) -> backends::BackendResult<backends::ProfileResult> {
    if request.command.is_empty() {
        return Err(
            "--with-os-threads requires a workload command (`-- <command>`); cannot pair OS-thread recording with endpoint-only attach"
                .into(),
        );
    }
    let choice = request
        .async_backend
        .unwrap_or(cli::AsyncBackendChoice::TokioConsole);
    if matches!(choice, cli::AsyncBackendChoice::OsThreads) {
        return Err("--with-os-threads cannot be combined with --async-backend os-threads".into());
    }
    let collector = backends::async_collectors()
        .iter()
        .copied()
        .find(|c| {
            if choice == cli::AsyncBackendChoice::Auto {
                c.backend_choice() == cli::AsyncBackendChoice::TokioConsole
            } else {
                c.backend_choice() == choice
            }
        })
        .ok_or(
            "--with-os-threads requires an async task collector (pass `--async-backend hstl` or build hotlap with `--features tokio-console`)",
        )?;
    let is_hstl = collector.backend_choice() == cli::AsyncBackendChoice::Hstl;
    if request.duration_secs == 0 {
        return Err("--duration-secs must be positive for dual capture".into());
    }
    if platform == "linux" {
        if offcpu_choice == Some(cli::OffcpuChoice::PerfSched) {
            return Err("perf-sched has no folded stacks for --with-os-threads; use --offcpu-method bpftrace".into());
        }
        probe_bpftrace_offcpu(runner).map_err(|err| {
            format!("--with-os-threads requires a usable bpftrace recorder on Linux: {err}")
        })?;
    }
    let endpoint_pair = if is_hstl {
        None
    } else {
        Some(resolve_dual_tcp_endpoint(
            request.tokio_console_addr.as_deref(),
        )?)
    };

    let private = tempfile::tempdir()?;
    let pid_path = private.path().join("workload.pid");
    let os_out = std::path::absolute(&request.out_dir)?.join("os_threads");
    let os_stitch_log = os_out.join(backends::task_stitch::STITCH_LOG_FILE);
    let os_metrics_log = os_out.join(backends::runtime_metrics::RUNTIME_METRICS_LOG_FILE);
    let mut os_request = request.clone();
    os_request.out_dir.clone_from(&os_out);
    os_request.command = build_dual_wrapped_command(
        &pid_path,
        endpoint_pair.as_ref().map(|(_, bind)| bind.as_str()),
        &os_stitch_log,
        &os_metrics_log,
        &request.command,
    );

    let mut attach_request = request.clone();
    attach_request.command.clear();
    attach_request.tokio_console_addr = endpoint_pair.as_ref().map(|(url, _)| url.clone());

    let started_at_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let (os_result, mut task_result) = collect_dual(collector, &attach_request, &pid_path, || {
        if platform == "macos" {
            MacosXctraceBackend::for_dual_capture(runner).profile(&os_request)
        } else {
            run_async_os_threads(
                &mut os_request,
                Some(cli::OffcpuChoice::Bpftrace),
                runner,
                platform,
            )
        }
    })?;
    let stitch_for_merge = if is_hstl {
        task_result = finalize_dual_hstl(
            request,
            task_result,
            started_at_unix_ms,
            &os_stitch_log,
            &os_metrics_log,
        )?;
        task_result.layout.raw_profile("task-stitch.hstl")
    } else {
        os_stitch_log
    };
    merge_dual_async_artifacts(
        request,
        &os_result,
        &mut task_result,
        &stitch_for_merge,
        runner,
        platform,
    )?;
    Ok(task_result)
}

fn build_dual_wrapped_command(
    pid_path: &std::path::Path,
    console_bind: Option<&str>,
    stitch_log: &std::path::Path,
    metrics_log: &std::path::Path,
    command: &[String],
) -> Vec<String> {
    let mut wrapped = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        r#"printf '%s\n' "$$" > "$1" || exit 1; shift; exec "$@""#.to_owned(),
        "hotlap-dual".to_owned(),
        pid_path.to_string_lossy().into_owned(),
        "env".to_owned(),
    ];
    if let Some(bind_value) = console_bind {
        wrapped.push(format!("TOKIO_CONSOLE_BIND={bind_value}"));
    }
    wrapped.push(format!(
        "{}={}",
        backends::task_stitch::STITCH_LOG_ENV,
        stitch_log.display()
    ));
    wrapped.push(format!(
        "{}={}",
        backends::runtime_metrics::RUNTIME_METRICS_LOG_ENV,
        metrics_log.display()
    ));
    if console_bind.is_none() {
        for (key, filename) in backends::rayon_events::LOGS {
            let path = stitch_log.with_file_name(format!("profile.raw.{filename}"));
            wrapped.push(format!("{key}={}", path.display()));
        }
    }
    wrapped.extend(command.iter().cloned());
    wrapped
}

fn finalize_dual_hstl(
    request: &ProfileRequest,
    mut task_result: backends::ProfileResult,
    started_at_unix_ms: u128,
    os_stitch_log: &std::path::Path,
    os_metrics_log: &std::path::Path,
) -> backends::BackendResult<backends::ProfileResult> {
    let dst_stitch = task_result.layout.raw_profile("task-stitch.hstl");
    if os_stitch_log != dst_stitch
        && os_stitch_log.is_file()
        && std::fs::rename(os_stitch_log, &dst_stitch).is_err()
    {
        std::fs::copy(os_stitch_log, &dst_stitch)?;
    }
    let dst_metrics = task_result.layout.raw_profile("runtime-metrics.jsonl");
    if os_metrics_log != dst_metrics
        && os_metrics_log.is_file()
        && std::fs::rename(os_metrics_log, &dst_metrics).is_err()
    {
        std::fs::copy(os_metrics_log, &dst_metrics)?;
    }
    for (_, filename) in backends::rayon_events::LOGS {
        let src = os_stitch_log.with_file_name(format!("profile.raw.{filename}"));
        let dst = task_result.layout.raw_profile(filename);
        if src != dst && src.is_file() && std::fs::rename(&src, &dst).is_err() {
            std::fs::copy(src, dst)?;
        }
    }
    task_result.manifest.started_at_unix_ms = started_at_unix_ms;
    task_result.manifest.command.clone_from(&request.command);
    task_result.manifest.duration_secs = Some(request.duration_secs);
    std::fs::write(
        task_result.layout.command_txt(),
        format!("{}\n", beam::detect::safe_command_line(&request.command)),
    )?;
    backends::hstl::finalize_hstl_artifacts_with_os_threads(
        task_result.layout,
        request,
        task_result.manifest,
        backends::ProfileCompletion::from_recorder(Some(0), None),
        &dst_stitch,
        &dst_metrics,
        true,
    )
}

fn collect_dual(
    collector: &dyn backends::async_runtime::AsyncCollector,
    request: &ProfileRequest,
    pid_path: &std::path::Path,
    run_os: impl FnOnce() -> backends::BackendResult<backends::ProfileResult>,
) -> backends::BackendResult<(backends::ProfileResult, backends::ProfileResult)> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    struct NotifyOnDrop<'a>(&'a AtomicBool);
    impl Drop for NotifyOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let os_done = AtomicBool::new(false);
    let task_failed = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let task_handle = scope.spawn(|| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                collector.collect_dual(request, pid_path, &os_done)
            }))
            .unwrap_or_else(|_| Err("async task collector thread panicked".into()));
            if !os_done.load(Ordering::Acquire)
                && !result
                    .as_ref()
                    .is_ok_and(|r| r.completion.exit_code() == Ok(0))
            {
                task_failed.store(true, Ordering::Release);
            }
            result
        });
        let os = {
            let _notify = NotifyOnDrop(&os_done);
            process::with_peer_failure(Arc::clone(&task_failed), run_os)
        };
        let task = task_handle
            .join()
            .map_err(|_| "async task collector thread panicked")?;
        if task_failed.load(Ordering::Acquire) && os.is_err() {
            let task = task?;
            return Err(format!(
                "Tokio task capture failed; see {}",
                task.layout.tool_errors_log().display()
            )
            .into());
        }
        Ok((os?, task?))
    })
}

fn resolve_dual_tcp_endpoint(raw: Option<&str>) -> backends::BackendResult<(String, String)> {
    let (url, bind) = if let Some(addr) = raw {
        let endpoint = backends::async_runtime::AsyncEndpoint::parse(addr)?;
        let backends::async_runtime::AsyncEndpoint::Tcp(url) = endpoint else {
            return Err(
                "Unix socket endpoints are not supported with --with-os-threads; use http://host:port"
                    .into(),
            );
        };
        let bind = url.strip_prefix("http://").unwrap_or(&url).to_owned();
        (url, bind)
    } else {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        drop(listener);
        let bind = addr.to_string();
        (format!("http://{bind}"), bind)
    };
    let addrs = std::net::ToSocketAddrs::to_socket_addrs(bind.as_str())?.collect::<Vec<_>>();
    let chosen = addrs
        .first()
        .ok_or_else(|| format!("no addresses for {url}"))?;
    for addr in &addrs {
        if addr.port() == 0 {
            return Err("dual capture requires a nonzero endpoint port".into());
        }
        if std::net::TcpStream::connect_timeout(addr, std::time::Duration::from_millis(100)).is_ok()
            || std::net::TcpListener::bind(addr)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
        {
            return Err(format!(
                "endpoint {url} is already in use; choose a free address for --with-os-threads"
            )
            .into());
        }
    }
    // Pin both sides to the same resolution even when localhost is dual-stack.
    Ok((format!("http://{chosen}"), chosen.to_string()))
}

fn detect_os_threads_lane_unit(os_dir: &std::path::Path) -> (String, String) {
    if let Ok(text) = std::fs::read_to_string(os_dir.join("run.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(unit) = val["measurement"]["weight_unit"].as_str()
    {
        return (unit.to_owned(), unit.to_owned());
    }
    if let Ok(text) = std::fs::read_to_string(os_dir.join("summary.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(unit) = val["weight_unit"].as_str()
    {
        return (unit.to_owned(), unit.to_owned());
    }
    ("samples".to_owned(), "samples".to_owned())
}

fn try_stitch_macos_xctrace(
    os_layout: &artifacts::ArtifactLayout,
    layout: &artifacts::ArtifactLayout,
    stitch_log_path: &std::path::Path,
    runner: &impl CommandRunner,
    diagnostics: &mut Vec<String>,
) -> Result<(String, backends::task_stitch::StitchStats), String> {
    let index = backends::task_stitch::TaskStitchIndex::from_path(stitch_log_path)
        .map_err(|err| format!("failed to read task stitch log: {err}"))?;
    if index.truncated_tail_dropped() {
        diagnostics.push(
            "task stitch warning: ignored truncated trailing stitch record (call TaskStitchRecorder::flush() on shutdown)"
                .to_owned(),
        );
    }
    if index.is_empty() {
        return Err("task stitch log contains no poll intervals".to_owned());
    }
    let trace_path = os_layout.raw_profile("xctrace.trace");
    let toc_out = runner
        .run(
            &process::CommandSpec::new("xctrace")
                .finalization()
                .args(["export", "--input"])
                .arg(trace_path.display().to_string())
                .arg("--toc"),
        )
        .map_err(|err| format!("failed to run xctrace export --toc: {err}"))?;
    if toc_out.status_code != Some(0) {
        return Err(format!(
            "xctrace export --toc exited with {:?}: {}",
            toc_out.status_code,
            String::from_utf8_lossy(&toc_out.stderr)
        ));
    }
    let toc_xml = std::str::from_utf8(&toc_out.stdout)
        .map_err(|err| format!("xctrace --toc output is not valid UTF-8: {err}"))?;
    let start_ns = backends::task_stitch::parse_xctrace_toc_start_ns(toc_xml)
        .ok_or_else(|| "missing <start-date> in xctrace --toc output".to_owned())?;
    let thread_state_xml = std::fs::read_to_string(os_layout.raw_profile("xctrace.xml"))
        .map_err(|err| format!("failed to read thread-state XML: {err}"))?;
    let switch_sample_xml =
        std::fs::read_to_string(os_layout.raw_profile("xctrace-context-switch-sample.xml"))
            .map_err(|err| format!("failed to read context-switch-sample XML: {err}"))?;
    let target_pid = std::fs::read_to_string(os_layout.root().join("xctrace-target.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let (folded, stats) = backends::task_stitch::stitch_xctrace_trace(
        start_ns,
        &thread_state_xml,
        &switch_sample_xml,
        &index,
        target_pid,
    )?;
    if !folded.trim().is_empty() {
        std::fs::write(layout.stacks_stitched_folded(), &folded)
            .map_err(|err| format!("failed to write stitched folded stacks: {err}"))?;
    }
    Ok((folded, stats))
}

fn collect_stitched_lane(
    os_layout: &artifacts::ArtifactLayout,
    task_result: &mut backends::ProfileResult,
    os_stitch_log: &std::path::Path,
    runner: &impl CommandRunner,
    platform: &str,
) -> backends::BackendResult<Option<crate::flamegraph::render::FlamegraphLane>> {
    if !os_stitch_log.is_file()
        || !std::fs::metadata(os_stitch_log).is_ok_and(|meta| meta.len() > 0)
    {
        return Ok(None);
    }
    let layout = &task_result.layout;
    let dst = layout.raw_profile("task-stitch.hstl");
    if os_stitch_log != dst && std::fs::rename(os_stitch_log, &dst).is_err() {
        std::fs::copy(os_stitch_log, &dst)?;
    }
    if !task_result.manifest.artifacts.contains(&dst) {
        task_result.manifest.artifacts.push(dst.clone());
    }
    if platform != "macos" {
        return Ok(None);
    }
    match try_stitch_macos_xctrace(
        os_layout,
        layout,
        &dst,
        runner,
        &mut task_result.manifest.diagnostics,
    ) {
        Ok((stitched_folded, stats)) => {
            task_result.manifest.diagnostics.push(format!(
                "task stitch: intervals={} matched_samples={} stitched_ns={} total_blocked_ns={}",
                stats.intervals_loaded,
                stats.matched_samples,
                stats.stitched_ns,
                stats.total_blocked_ns
            ));
            if stitched_folded.trim().is_empty() {
                return Ok(None);
            }
            let stitched_path = layout.stacks_stitched_folded();
            if !task_result.manifest.artifacts.contains(&stitched_path) {
                task_result.manifest.artifacts.push(stitched_path);
            }
            Ok(Some(crate::flamegraph::render::FlamegraphLane {
                id: "stitched_os_threads".to_owned(),
                title: "OS Worker Threads (Stitched Work)".to_owned(),
                scope: "stitched_os_threads".to_owned(),
                unit: "nanoseconds".to_owned(),
                count_name: "ns".to_owned(),
                folded_stacks: stitched_folded,
            }))
        }
        Err(err) => {
            task_result
                .manifest
                .diagnostics
                .push(format!("task stitch skipped: {err}"));
            Ok(None)
        }
    }
}

fn merge_dual_async_artifacts(
    request: &ProfileRequest,
    os_result: &backends::ProfileResult,
    task_result: &mut backends::ProfileResult,
    os_stitch_log: &std::path::Path,
    runner: &impl CommandRunner,
    platform: &str,
) -> backends::BackendResult<()> {
    let mut lanes = Vec::new();
    if let Some(stitched_lane) = collect_stitched_lane(
        &os_result.layout,
        task_result,
        os_stitch_log,
        runner,
        platform,
    )? {
        lanes.push(stitched_lane);
    }
    let layout = &task_result.layout;
    let os_stacks_src = os_result.layout.stacks_folded();
    if let Ok(os_folded) = std::fs::read_to_string(&os_stacks_src)
        && !os_folded.trim().is_empty()
    {
        let os_stacks_dst = layout.stacks_folded();
        std::fs::write(&os_stacks_dst, &os_folded)?;
        if !task_result.manifest.artifacts.contains(&os_stacks_dst) {
            task_result.manifest.artifacts.push(os_stacks_dst);
        }
        let (unit, count_name) = detect_os_threads_lane_unit(os_result.layout.root());
        lanes.push(crate::flamegraph::render::FlamegraphLane {
            id: "os_threads".to_owned(),
            title: "OS Worker Threads".to_owned(),
            scope: backends::ASYNC_OS_THREADS_SCOPE.to_owned(),
            unit,
            count_name,
            folded_stacks: os_folded,
        });
    }
    for (id, title, path) in [
        (
            "tasks_busy",
            "Tokio Tasks (Busy poll time)",
            layout.stacks_tasks_busy_folded(),
        ),
        (
            "tasks_scheduled",
            "Tokio Tasks (Scheduled queue wait)",
            layout.stacks_tasks_scheduled_folded(),
        ),
    ] {
        if let Ok(folded) = std::fs::read_to_string(&path)
            && !folded.trim().is_empty()
        {
            lanes.push(crate::flamegraph::render::FlamegraphLane {
                id: id.to_owned(),
                title: title.to_owned(),
                scope: id.to_owned(),
                unit: "nanoseconds".to_owned(),
                count_name: "ns".to_owned(),
                folded_stacks: folded,
            });
        }
    }
    if !lanes.is_empty() {
        let flamegraph_path = layout.flamegraph_svg();
        let req = crate::flamegraph::MultiLaneFlamegraphRequest {
            title: request
                .name
                .clone()
                .unwrap_or_else(|| "Hot Lap Async (OS Threads + Runtime Work)".to_owned()),
            subtitle: Some(
                "Each lane uses its own independent scale; do not sum across lanes.".to_owned(),
            ),
            lanes,
            output: flamegraph_path.clone(),
        };
        crate::flamegraph::BuiltinFlamegraphRenderer.render_lanes(&req)?;
        if !task_result.manifest.artifacts.contains(&flamegraph_path) {
            task_result.manifest.artifacts.push(flamegraph_path);
        }
    }
    finalize_dual_manifest(request, os_result, task_result)
}

fn finalize_dual_manifest(
    request: &ProfileRequest,
    os_result: &backends::ProfileResult,
    task_result: &mut backends::ProfileResult,
) -> backends::BackendResult<()> {
    let layout = &task_result.layout;
    for path in [
        os_result.layout.run_json(),
        os_result.layout.summary_json(),
        os_result.layout.capture_json(),
    ] {
        if path.is_file() && !task_result.manifest.artifacts.contains(&path) {
            task_result.manifest.artifacts.push(path);
        }
    }
    task_result.manifest.command.clone_from(&request.command);
    "command_dual".clone_into(&mut task_result.manifest.record_target);
    task_result.manifest.exit_status = os_result.manifest.exit_status;
    task_result.manifest.diagnostics.push(
        "dual capture: OS worker threads + runtime work (separate lanes; do not sum across scopes)"
            .to_owned(),
    );
    let Some(manifest::NativeMeasurement::AsyncRuntime {
        dual_completion, ..
    }) = &mut task_result.manifest.measurement
    else {
        return Err("dual capture requires an async runtime measurement".into());
    };
    let (completion, report) = combined_completion(task_result.completion, os_result.completion)?;
    *dual_completion = Some(report);
    task_result.completion = completion;
    if task_result.completion.workload == backends::WorkloadOutcome::DurationLimited {
        task_result
            .manifest
            .diagnostics
            .push("dual capture reached the requested duration".to_owned());
    }
    let os_capture = match capture::CaptureRecord::read_from_path(&os_result.layout.capture_json())
    {
        Ok(record) => Some(record),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let task_capture = match capture::CaptureRecord::read_from_path(&layout.capture_json()) {
        Ok(record) => record,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            capture::CaptureRecord::from_legacy_manifest(&task_result.manifest)
        }
        Err(error) => return Err(error.into()),
    };
    capture::CaptureRecord::merge_dual_async(&task_result.manifest, os_capture, task_capture)
        .publish_manifest_and_capture(layout, &mut task_result.manifest)?;
    Ok(())
}

fn combined_completion(
    tasks: backends::ProfileCompletion,
    os_threads: backends::ProfileCompletion,
) -> backends::BackendResult<(backends::ProfileCompletion, manifest::DualCompletion)> {
    let completion = if tasks.exit_code()? == 0 {
        os_threads
    } else {
        tasks
    };
    Ok((
        completion,
        manifest::DualCompletion {
            tasks,
            os_threads,
            exit_code: completion.exit_code()?,
        },
    ))
}

fn select_linux_offcpu_method(
    choice: Option<cli::OffcpuChoice>,
    runner: &impl CommandRunner,
) -> backends::BackendResult<OffcpuMethod> {
    Ok(match choice {
        Some(cli::OffcpuChoice::PerfSched) => OffcpuMethod::PerfSched,
        Some(cli::OffcpuChoice::Bpftrace) => OffcpuMethod::Bpftrace,
        None => match probe_perf_sched(runner) {
            Ok(()) => OffcpuMethod::PerfSched,
            Err(perf_error) => {
                probe_bpftrace_offcpu(runner).map_err(|bpf_error| {
                    format!(
                        "blocked-time profiling needs a usable native recorder: perf: {perf_error}; bpftrace: {bpf_error}"
                    )
                })?;
                OffcpuMethod::Bpftrace
            }
        },
    })
}

fn run_async_os_threads(
    request: &mut ProfileRequest,
    offcpu_choice: Option<cli::OffcpuChoice>,
    runner: &impl CommandRunner,
    platform: &str,
) -> backends::BackendResult<backends::ProfileResult> {
    if request.command.is_empty() {
        return Err(
            "OS worker-thread async profiling requires a workload command; pass `-- <command>` or use `--tokio-console-addr <URI>` with `--features tokio-console`"
                .into(),
        );
    }
    match platform {
        "linux" => {
            request.offcpu_method = Some(select_linux_offcpu_method(offcpu_choice, runner)?);
            OffcpuBackend::new(runner).profile(request)
        }
        "macos" => MacosXctraceBackend::new(runner).profile(request),
        other => Err(format!("async profiling is not supported on {other}").into()),
    }
}

fn probe_perf_sched(runner: &impl CommandRunner) -> Result<(), String> {
    let resolved = runner
        .resolve_tool(&tools::PERF)
        .map_err(|error| error.to_string())?;
    let temporary = tempfile::tempdir().map_err(|error| error.to_string())?;
    let command = process::CommandSpec::new(&resolved.launch_program)
        .args(resolved.launch_args)
        .args([
            "sched".to_string(),
            "record".to_string(),
            "-o".to_string(),
            temporary
                .path()
                .join("probe.perf.data")
                .display()
                .to_string(),
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            ":".to_string(),
        ]);
    check_recorder_probe(runner, &command)
}

fn probe_bpftrace_offcpu(runner: &impl CommandRunner) -> Result<(), String> {
    let resolved = runner
        .resolve_tool(&tools::BPFTRACE)
        .map_err(|error| error.to_string())?;
    let temporary = tempfile::tempdir().map_err(|error| error.to_string())?;
    let output_path = temporary.path().join("probe.bpftrace");
    let command = process::CommandSpec::new(&resolved.launch_program)
        .args(resolved.launch_args)
        .args([
            "-e".to_string(),
            backends::offcpu::offcpu_bpftrace_program(1, true),
            "-c".to_string(),
            "sh -c :".to_string(),
            "--unsafe".to_string(),
            "-o".to_string(),
            output_path.display().to_string(),
        ]);
    check_recorder_probe(runner, &command)
}

fn check_recorder_probe(
    runner: &impl CommandRunner,
    command: &process::CommandSpec,
) -> Result<(), String> {
    let output = runner.run(command).map_err(|error| error.to_string())?;
    if output.status_code == Some(0) {
        Ok(())
    } else {
        Err(format!(
            "capability probe exited with {:?}: {}",
            output.status_code,
            String::from_utf8_lossy(&output.stderr).trim(),
        ))
    }
}

fn run_non_profile_command<R, F>(
    command: CliCommand,
    runner: &R,
    flamegraph_renderer: &F,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    match command {
        CliCommand::Plumbing { command } => {
            run_plumbing_command(command, runner, flamegraph_renderer)
        }
        CliCommand::Analyze(command) => analyze_report_for_cli(&command),
        CliCommand::Scale(command) => scale::run(&command, runner),
        CliCommand::Memory(_)
        | CliCommand::Cpu(_)
        | CliCommand::Offcpu(_)
        | CliCommand::Latency(_)
        | CliCommand::Async(_)
        | CliCommand::Profile(_) => unreachable!("profile invocations returned earlier"),
    }
}

fn run_plumbing_command<R, F>(
    command: PlumbingCommand,
    runner: &R,
    flamegraph_renderer: &F,
) -> backends::BackendResult<CliOutput>
where
    R: CommandRunner,
    F: FlamegraphRenderer,
{
    match command {
        PlumbingCommand::Fold(command) => {
            if let Some(pid) = command.xctrace_pid {
                let cpu = fold_cpu(&std::fs::read_to_string(command.input)?, pid)?;
                return Ok(CliOutput {
                    stdout: cpu.folded,
                    ..CliOutput::default()
                });
            }
            let options = FoldOptions {
                count_periods: command.count_periods_enabled(),
                inline: command.inline_frames.enabled(),
            };
            let stdout = fold_perfdata_for_cli(
                &command.input,
                options,
                command.symbols,
                command.symbolizer,
                runner,
            )?;
            Ok(CliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        }
        PlumbingCommand::PerfScript(command) => {
            let stdout = perf_script_for_cli(
                &command.input,
                command.symbols,
                command.inline_frames.enabled(),
                command.symbolizer,
                runner,
            )?;
            Ok(CliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        }
        PlumbingCommand::Flamegraph(command) => {
            let inline = command.inline_frames.enabled();
            let output = command
                .output
                .unwrap_or_else(|| std::path::PathBuf::from("flamegraph.svg"));
            if let Some(pid) = command.xctrace_pid {
                let cpu = fold_cpu(&std::fs::read_to_string(command.input)?, pid)?;
                cpu.render(&output, &command.title)?;
                return Ok(CliOutput::default());
            }
            let folded_stacks = fold_perfdata_for_cli(
                &command.input,
                FoldOptions {
                    count_periods: true,
                    inline,
                },
                command.symbols,
                command.symbolizer,
                runner,
            )?;
            let render = flamegraph_renderer.render(&FlamegraphRequest {
                title: command.title,
                folded_stacks,
                output,
            })?;
            Ok(CliOutput {
                stdout: String::new(),
                stderr: String::from_utf8_lossy(&render.stderr).into_owned(),
                exit_code: 0,
            })
        }
        PlumbingCommand::Summarize(command) => {
            let stdout = summarize_artifact_dir(&command.artifact_dir, command.json)?;
            Ok(CliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        }
        PlumbingCommand::Parse { command } => run_parse_command(command),
    }
}

fn run_parse_command(command: ParseCommand) -> backends::BackendResult<CliOutput> {
    match command {
        ParseCommand::Perf { command } => run_parse_perf_command(command),
        ParseCommand::Flamegraph { command } => run_parse_flamegraph_command(command),
        ParseCommand::Hstl { command } => run_parse_hstl_command(command),
        ParseCommand::Beam { command } => run_parse_beam_command(command),
    }
}

fn run_parse_beam_command(command: ParseBeamCommand) -> backends::BackendResult<CliOutput> {
    use crate::beam::diagnostics::{parse_lcnt_reader, parse_tprof_reader};
    use std::fmt::Write as _;

    let stdout = match command {
        ParseBeamCommand::Summary(args) => {
            let prefixes: Vec<&str> = args.app_prefixes.iter().map(String::as_str).collect();
            let report = beam::report::analyze_beam_sidecar_path(
                &args.input,
                &prefixes,
                beam::capture::SidecarLimits::default(),
            )?;
            if let Some(out_dir) = &args.out {
                let started_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis());
                let capture_id = format!("cap-beam-{started_ms}");
                let _ =
                    beam::report::write_beam_artifacts(&report, out_dir, &capture_id, started_ms)?;
            }
            let stdout = if args.json {
                format!("{}\n", serde_json::to_string_pretty(&report)?)
            } else {
                report.text()
            };
            return Ok(CliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            });
        }
        ParseBeamCommand::Tprof(args) => {
            let input = std::fs::File::open(&args.input)?;
            let prefixes = args
                .app_prefixes
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let report = parse_tprof_reader(input, args.mode, &prefixes)?;
            if args.json {
                format!("{}\n", serde_json::to_string_pretty(&report)?)
            } else {
                let mut text = format!(
                    "BEAM tprof ({:?}): {} entries, {} skipped lines\n{}\n",
                    report.mode,
                    report.entries.len(),
                    report.skipped_lines,
                    report.lab_only_note
                );
                for entry in report.entries.iter().take(20) {
                    let _ = writeln!(
                        text,
                        "  {} calls={} {}={}",
                        beam::symbols::escape_terminal(&entry.symbol.display),
                        entry.calls,
                        entry.unit,
                        entry.measurement
                    );
                }
                text
            }
        }
        ParseBeamCommand::Lcnt(args) => {
            let input = std::fs::File::open(&args.input)?;
            let report = parse_lcnt_reader(input)?;
            if args.json {
                format!("{}\n", serde_json::to_string_pretty(&report)?)
            } else {
                let mut text = format!(
                    "BEAM lcnt: {} locks, {} skipped lines\n{}\n",
                    report.locks.len(),
                    report.skipped_lines,
                    report.lab_only_note
                );
                for lock in report.locks.iter().take(20) {
                    let _ = writeln!(
                        text,
                        "  {} tries={} collisions={} ratio={:.4} wait_us={}",
                        beam::symbols::escape_terminal(&lock.lock),
                        lock.tries,
                        lock.collisions,
                        lock.collision_ratio,
                        lock.wait_time_us
                    );
                }
                text
            }
        }
    };
    Ok(CliOutput {
        stdout,
        stderr: String::new(),
        exit_code: 0,
    })
}

fn run_parse_hstl_command(command: ParseHstlCommand) -> backends::BackendResult<CliOutput> {
    match command {
        ParseHstlCommand::Summary(args) => {
            let thresholds: &[u64] = if args.thresholds_ns.is_empty() {
                &backends::task_stitch::DEFAULT_LONG_POLL_THRESHOLDS_NS
            } else {
                &args.thresholds_ns
            };
            let stdout = summarize_stitch_log_file(&args.input, thresholds, args.limit, args.json)?;
            Ok(CliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }
}

fn run_parse_perf_command(command: ParsePerfCommand) -> backends::BackendResult<CliOutput> {
    match command {
        ParsePerfCommand::Summary(command) => {
            let stdout = analyze_perfdata_for_cli(&command.analyze_args())?;
            Ok(CliOutput {
                stdout,
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }
}

fn run_parse_flamegraph_command(
    command: ParseFlamegraphCommand,
) -> backends::BackendResult<CliOutput> {
    let stdout = match command {
        ParseFlamegraphCommand::Top(command) => {
            analyze_flamegraph_for_cli(&command.analyze_args())?
        }
        ParseFlamegraphCommand::Search(command) => {
            analyze_flamegraph_for_cli(&command.analyze_args())?
        }
        ParseFlamegraphCommand::Syscalls(command) => {
            analyze_flamegraph_for_cli(&command.analyze_args())?
        }
        ParseFlamegraphCommand::Summary(command) => {
            analyze_flamegraph_for_cli(&command.analyze_args())?
        }
        ParseFlamegraphCommand::Diff(command) => {
            analyze_flamegraph_for_cli(&command.analyze_args())?
        }
    };
    Ok(CliOutput {
        stdout,
        stderr: String::new(),
        exit_code: 0,
    })
}

fn analyze_perfdata_for_cli(command: &AnalyzePerfdataArgs) -> backends::BackendResult<String> {
    let analysis = analyze_perfdata_file(&command.input, command.limit)?;
    render_perfdata_analysis(&analysis, command.json)
}

fn render_perfdata_analysis(
    analysis: &PerfdataAnalysis,
    json: bool,
) -> backends::BackendResult<String> {
    use std::fmt::Write as _;

    if json {
        return Ok(format!("{}\n", serde_json::to_string_pretty(analysis)?));
    }

    let mut output = String::new();
    writeln!(output, "records: {}", analysis.total_records)?;
    writeln!(output, "samples: {}", analysis.total_samples)?;
    writeln!(output, "weighted samples: {}", analysis.weighted_samples)?;
    summary::write_perf_loss_counters(
        &mut output,
        analysis.lost_records,
        analysis.lost_samples,
        analysis.dropped_samples,
    )?;
    if let Some(duration) = analysis.profile.timeline.duration_ns {
        writeln!(output, "sample span (ns): {duration}")?;
    }
    writeln!(
        output,
        "untimed samples: {}",
        analysis.profile.timeline.untimed_samples
    )?;
    writeln!(output, "timeline (1 second buckets)")?;
    for bucket in &analysis.profile.timeline.buckets {
        writeln!(
            output,
            "{} ns: {} samples, {} weight",
            bucket.start_offset_ns, bucket.samples, bucket.weighted_samples
        )?;
    }
    writeln!(output)?;
    writeln!(output, "threads")?;
    for thread in &analysis.threads {
        writeln!(
            output,
            "{:>10} {:>10} {:>7}  {}",
            thread.weighted_samples, thread.samples, thread.tid, thread.comm
        )?;
    }
    writeln!(output)?;
    writeln!(output, "top leaf ips")?;
    for ip in &analysis.top_leaf_ips {
        writeln!(
            output,
            "{:>10} {:>10}  {}",
            ip.weighted_samples, ip.samples, ip.ip
        )?;
    }
    writeln!(output)?;
    writeln!(output, "top edges")?;
    for edge in &analysis.top_edges {
        writeln!(
            output,
            "{:>10} {:>10}  {} -> {}",
            edge.weighted_samples, edge.samples, edge.caller, edge.callee
        )?;
    }
    Ok(output)
}

fn resolve_flamegraph_input_path(
    input: &std::path::Path,
) -> backends::BackendResult<std::path::PathBuf> {
    if !input.is_dir() {
        return Ok(input.to_path_buf());
    }
    let svg_path = ArtifactLayout::new(input.to_path_buf()).flamegraph_svg();
    if svg_path.is_file() {
        Ok(svg_path)
    } else {
        Err(format!(
            "directory '{}' does not contain {}; for non-flamegraph captures (such as latency or memory), run `hotlap plumbing summarize {}`",
            input.display(),
            artifacts::FLAMEGRAPH_SVG,
            input.display(),
        )
        .into())
    }
}

fn analyze_report_for_cli(command: &FlamegraphReportArgs) -> backends::BackendResult<CliOutput> {
    if let Some(FlamegraphReportCommand::Callers {
        pattern,
        self_samples,
    }) = &command.mode
    {
        let min_percent = command.min_percent.unwrap_or(0.0);
        let callers = analysis::analyze_callers_input(
            &command.input,
            command.lane.as_deref(),
            pattern,
            *self_samples,
            command.limit,
            min_percent,
        )?;
        let mut stderr = String::new();
        if !command.json {
            for warning in &callers.warnings {
                use std::fmt::Write as _;
                let _ = writeln!(stderr, "Warning: {}", folded::printable_field(warning));
            }
        }
        return Ok(CliOutput {
            stdout: analysis::render_callers_report(&callers, command.json)?,
            stderr,
            exit_code: 0,
        });
    }
    let mut report = analysis::analyze_input(&command.input, command.lane.as_deref())?;
    let min_percent = command.min_percent.unwrap_or(match command.mode {
        Some(FlamegraphReportCommand::Search { .. }) => 0.0,
        Some(FlamegraphReportCommand::Diff { .. }) => 0.01,
        _ => 1.0,
    });
    let rules = command
        .categories
        .as_ref()
        .map(|path| {
            let json = std::fs::read_to_string(path).map_err(|error| {
                output::with_path_context("failed to read --categories file", path, &error)
            })?;
            parse_category_rules(&json)
        })
        .transpose()?
        .unwrap_or_default();
    if matches!(command.mode, None | Some(FlamegraphReportCommand::Summary)) {
        report.recategorize(&rules, command.limit, min_percent);
    }
    if let Some(mode) = &command.mode {
        let mut stderr = String::new();
        if !command.json {
            for warning in &report.warnings {
                use std::fmt::Write as _;
                let _ = writeln!(stderr, "Warning: {}", folded::printable_field(warning));
            }
        }
        let stdout = dispatch_report_mode(
            &report,
            mode,
            command.lane.as_deref(),
            command.limit,
            min_percent,
            command.json,
            &mut stderr,
        )?;
        return Ok(CliOutput {
            stdout,
            stderr,
            exit_code: 0,
        });
    }
    report.truncate_for_report(command.limit, min_percent);
    Ok(CliOutput {
        stdout: analysis::render_analysis_report(&report, command.json)?,
        stderr: String::new(),
        exit_code: 0,
    })
}

fn dispatch_report_mode(
    report: &analysis::ProfileAnalysis,
    mode: &FlamegraphReportCommand,
    lane: Option<&str>,
    limit: usize,
    min_percent: f64,
    json: bool,
    stderr: &mut String,
) -> backends::BackendResult<String> {
    let entries = if mode.uses_self_samples() {
        &report.self_samples
    } else {
        &report.inclusive
    };
    match mode {
        FlamegraphReportCommand::Top { .. } => {
            let selected = top_entries(entries, limit, min_percent);
            if !json && selected.is_empty() {
                return Ok(analysis::empty_top_notice(
                    limit,
                    min_percent,
                    entries.len(),
                ));
            }
            render_flamegraph_entries(&selected, json)
        }
        FlamegraphReportCommand::Search { pattern, .. } => {
            let found = search_entries(entries, pattern);
            let selected = top_entries(&found, limit, min_percent);
            if !json && selected.is_empty() {
                return Ok(analysis::empty_search_notice(
                    pattern,
                    found.len(),
                    limit,
                    min_percent,
                ));
            }
            render_flamegraph_entries(&selected, json)
        }
        FlamegraphReportCommand::Callers { .. } => {
            unreachable!("callers mode handled before profile analysis")
        }
        FlamegraphReportCommand::Syscalls => {
            let selected = top_entries(&report.syscalls, limit, min_percent);
            if !json && selected.is_empty() {
                return Ok(analysis::empty_syscalls_notice(
                    report.any_syscall_samples,
                    limit,
                    min_percent,
                ));
            }
            render_flamegraph_entries(&selected, json)
        }
        FlamegraphReportCommand::Summary => render_flamegraph_categories(&report.categories, json),
        FlamegraphReportCommand::Diff { other, .. } => {
            let other_report = analysis::analyze_input(other, lane)?;
            if !json {
                for warning in &other_report.warnings {
                    if !report.warnings.contains(warning) {
                        use std::fmt::Write as _;
                        let _ = writeln!(stderr, "Warning: {}", folded::printable_field(warning));
                    }
                }
            }
            diff_reports(
                report,
                &other_report,
                mode.uses_self_samples(),
                limit,
                min_percent,
                json,
            )
        }
    }
}

fn analyze_flamegraph_for_cli(command: &AnalyzeFlamegraphArgs) -> backends::BackendResult<String> {
    let input_path = resolve_flamegraph_input_path(&command.input)?;
    let svg = std::fs::read_to_string(&input_path).map_err(|error| {
        output::with_path_context("failed to read flamegraph input", &input_path, &error)
    })?;
    let mut report = analysis::ProfileAnalysis::from_legacy_svg(
        parse_report_lane_with_metadata(&svg, None)?,
        &input_path,
    );
    if matches!(command.mode, FlamegraphAnalysisMode::Summary) {
        report.recategorize(&[], command.limit, command.min_percent);
    }
    let mut stderr = String::new();
    match command.mode {
        FlamegraphAnalysisMode::Top => dispatch_report_mode(
            &report,
            &FlamegraphReportCommand::Top {
                self_samples: false,
            },
            None,
            command.limit,
            command.min_percent,
            command.json,
            &mut stderr,
        ),
        FlamegraphAnalysisMode::Search => dispatch_report_mode(
            &report,
            &FlamegraphReportCommand::Search {
                pattern: command.search.clone().unwrap_or_default(),
                self_samples: false,
            },
            None,
            command.limit,
            command.min_percent,
            command.json,
            &mut stderr,
        ),
        FlamegraphAnalysisMode::Syscalls => dispatch_report_mode(
            &report,
            &FlamegraphReportCommand::Syscalls,
            None,
            command.limit,
            command.min_percent,
            command.json,
            &mut stderr,
        ),
        FlamegraphAnalysisMode::Summary => dispatch_report_mode(
            &report,
            &FlamegraphReportCommand::Summary,
            None,
            command.limit,
            command.min_percent,
            command.json,
            &mut stderr,
        ),
        FlamegraphAnalysisMode::Diff => {
            let other = command
                .other
                .as_deref()
                .ok_or("other SVG is required for flamegraph diff")?;
            let other_path = resolve_flamegraph_input_path(other)?;
            let other_svg = std::fs::read_to_string(&other_path).map_err(|error| {
                output::with_path_context(
                    "failed to read flamegraph diff input",
                    &other_path,
                    &error,
                )
            })?;
            let other_report = analysis::ProfileAnalysis::from_legacy_svg(
                parse_report_lane_with_metadata(&other_svg, None)?,
                &other_path,
            );
            diff_reports(
                &report,
                &other_report,
                false,
                command.limit,
                command.min_percent,
                command.json,
            )
        }
    }
}

fn diff_reports(
    before: &analysis::ProfileAnalysis,
    after: &analysis::ProfileAnalysis,
    use_self: bool,
    limit: usize,
    min_percent: f64,
    json: bool,
) -> backends::BackendResult<String> {
    analysis::validate_diff_compatibility(&before.source, &after.source)?;
    let before_entries = if use_self {
        &before.self_samples
    } else {
        &before.inclusive
    };
    let after_entries = if use_self {
        &after.self_samples
    } else {
        &after.inclusive
    };
    let mut deltas = diff_flamegraphs(before_entries, after_entries, min_percent);
    deltas.truncate(limit);
    if !json && deltas.is_empty() {
        let identical = before_entries == after_entries;
        return Ok(analysis::empty_diff_notice(limit, min_percent, identical));
    }
    render_flamegraph_deltas(&deltas, json)
}

fn render_flamegraph_entries(
    entries: &[FlamegraphEntry],
    json: bool,
) -> backends::BackendResult<String> {
    if json {
        Ok(format!("{}\n", serde_json::to_string_pretty(entries)?))
    } else {
        Ok(analysis::render_entries_string(entries))
    }
}

fn render_flamegraph_categories(
    categories: &[FlamegraphCategory],
    json: bool,
) -> backends::BackendResult<String> {
    if json {
        Ok(format!("{}\n", serde_json::to_string_pretty(categories)?))
    } else {
        Ok(analysis::render_categories_string(categories))
    }
}

fn render_flamegraph_deltas(
    deltas: &[FlamegraphDelta],
    json: bool,
) -> backends::BackendResult<String> {
    if json {
        Ok(format!("{}\n", serde_json::to_string_pretty(deltas)?))
    } else {
        Ok(analysis::render_deltas_string(deltas))
    }
}

fn summarize_stitch_log_file(
    path: &std::path::Path,
    thresholds_ns: &[u64],
    task_limit: usize,
    json: bool,
) -> backends::BackendResult<String> {
    let mut summary = backends::task_stitch::analyze_stitch_log_path(path, thresholds_ns)?;
    summary.by_task.truncate(task_limit);
    if json {
        Ok(format!("{}\n", serde_json::to_string_pretty(&summary)?))
    } else {
        Ok(summary.text_with_limit(task_limit))
    }
}

fn summarize_artifact_dir(path: &std::path::Path, json: bool) -> backends::BackendResult<String> {
    if path.is_file() {
        return summarize_stitch_log_file(
            path,
            &backends::task_stitch::DEFAULT_LONG_POLL_THRESHOLDS_NS,
            25,
            json,
        );
    }
    let layout = ArtifactLayout::new(path.to_path_buf());
    let has_legacy_json = layout.summary_json().is_file();
    let has_legacy_txt = layout.summary_txt().is_file();
    let has_capture = layout.capture_json().is_file();

    // Keep text and JSON bound to the same source: only prefer legacy summaries
    // when both formats exist together, otherwise prefer capture.json when present.
    if has_legacy_json && has_legacy_txt {
        let summary_path = if json {
            layout.summary_json()
        } else {
            layout.summary_txt()
        };
        let summary = std::fs::read_to_string(&summary_path).map_err(|error| {
            output::with_path_context("failed to read capture summary", &summary_path, &error)
        })?;
        return Ok(summary);
    }
    if has_capture {
        let capture_path = layout.capture_json();
        let capture_json = std::fs::read_to_string(&capture_path).map_err(|error| {
            output::with_path_context("failed to read capture metadata", &capture_path, &error)
        })?;
        let record = capture::CaptureRecord::from_json_str(&capture_json)?;
        let summary = record.summarize()?;
        return if json {
            Ok(format!("{}\n", serde_json::to_string_pretty(&summary)?))
        } else {
            Ok(capture::render_capture_summary_text(&summary))
        };
    }
    let summary_path = if json {
        layout.summary_json()
    } else {
        layout.summary_txt()
    };
    match std::fs::read_to_string(&summary_path) {
        Ok(summary) => Ok(summary),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            summarize_folded_artifact(&layout, json)
        }
        Err(error) => {
            Err(
                output::with_path_context("failed to read capture summary", &summary_path, &error)
                    .into(),
            )
        }
    }
}

fn summarize_folded_artifact(
    layout: &ArtifactLayout,
    json: bool,
) -> backends::BackendResult<String> {
    let folded_path = layout.stacks_folded();
    let folded_stacks = match std::fs::read_to_string(&folded_path) {
        Ok(folded_stacks) => folded_stacks,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let perf_path = layout.raw_profile("perf.data");
            if perf_path.is_file() {
                let folded = fold_perfdata_file(&perf_path).map_err(|error| {
                    format!("failed to fold '{}': {error}", perf_path.display())
                })?;
                return render_folded_summary(&folded, json);
            }
            for raw_name in ["task-stitch.hstl", "task-stitch.jsonl"] {
                let stitch_path = layout.raw_profile(raw_name);
                if stitch_path.is_file() {
                    return summarize_stitch_log_file(
                        &stitch_path,
                        &backends::task_stitch::DEFAULT_LONG_POLL_THRESHOLDS_NS,
                        25,
                        json,
                    );
                }
            }
            return Err(format!(
                "artifact directory '{}' not found or empty: no summary, capture metadata, folded stacks, perf.data, or task stitch log to summarize",
                layout.root().display()
            )
            .into());
        }
        Err(error) => {
            return Err(output::with_path_context(
                "failed to read folded stacks",
                &folded_path,
                &error,
            )
            .into());
        }
    };
    render_folded_summary(&folded_stacks, json)
}

fn render_folded_summary(folded_stacks: &str, json: bool) -> backends::BackendResult<String> {
    let summary = summarize_folded_stacks(folded_stacks);
    if json {
        Ok(format!("{}\n", serde_json::to_string_pretty(&summary)?))
    } else {
        Ok(render_folded_stack_summary_text(&summary))
    }
}

fn fold_perfdata_for_cli<R>(
    path: &std::path::Path,
    options: FoldOptions,
    symbols: bool,
    symbolizer: SymbolizerKind,
    runner: &R,
) -> backends::BackendResult<String>
where
    R: CommandRunner,
{
    let mut output = Vec::new();
    write_perfdata_for_cli(
        path,
        options,
        symbols,
        symbolizer,
        runner,
        PerfdataOutput::Folded,
        &mut output,
    )?;
    Ok(String::from_utf8(output)?)
}

fn perf_script_for_cli<R>(
    path: &std::path::Path,
    symbols: bool,
    inline: bool,
    symbolizer: SymbolizerKind,
    runner: &R,
) -> backends::BackendResult<String>
where
    R: CommandRunner,
{
    let options = FoldOptions {
        count_periods: true,
        inline,
    };
    let mut output = Vec::new();
    write_perfdata_for_cli(
        path,
        options,
        symbols,
        symbolizer,
        runner,
        PerfdataOutput::PerfScript,
        &mut output,
    )?;
    Ok(String::from_utf8(output)?)
}

#[derive(Clone, Copy)]
enum PerfdataOutput {
    Folded,
    PerfScript,
}

fn write_perfdata_for_cli<R: CommandRunner>(
    path: &std::path::Path,
    options: FoldOptions,
    symbols: bool,
    symbolizer: SymbolizerKind,
    runner: &R,
    format: PerfdataOutput,
    writer: &mut impl std::io::Write,
) -> backends::BackendResult<()> {
    if symbols {
        let resolver =
            perf_symbol_resolver_for_current_home_with_symbolizer(runner, path, symbolizer);
        match format {
            PerfdataOutput::Folded => {
                write_folded_perfdata_file_with_symbols(path, options, &resolver, writer)?;
            }
            PerfdataOutput::PerfScript => {
                write_inferno_perf_script_file_with_symbols(path, options, &resolver, writer)?;
            }
        }
    } else {
        match format {
            PerfdataOutput::Folded => {
                write_folded_perfdata_file_with_options(path, options, writer)?;
            }
            PerfdataOutput::PerfScript => {
                write_inferno_perf_script_file_with_options(path, options, writer)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io;

    #[test]
    fn dual_completion_preserves_failures_and_workload_exit() {
        use backends::{ProfileCompletion, WorkloadOutcome};
        let success = ProfileCompletion::from_recorder(Some(0), None);
        let failed = ProfileCompletion {
            recorder_status: Some(1),
            workload: WorkloadOutcome::Incomplete,
            cancellation_signal: None,
        };
        for status in [0, 7] {
            let os = ProfileCompletion {
                workload: WorkloadOutcome::Completed(status),
                ..success
            };
            let (completion, report) = combined_completion(failed, os).unwrap();
            assert_eq!(completion, failed);
            let json = serde_json::to_value(report).unwrap();
            assert_eq!(json["exit_code"], 1);
            assert_eq!(json["tasks"]["workload"]["outcome"], "incomplete");
            assert_eq!(json["os_threads"]["workload"]["exit_status"], status);
            let (completion, report) = combined_completion(success, os).unwrap();
            assert_eq!(completion, os);
            assert_eq!(i32::from(report.exit_code), status);
        }
        assert_eq!(combined_completion(success, failed).unwrap().0, failed);
    }

    struct BrokenPipeWriter;

    impl io::Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ProbeRunner {
        commands: RefCell<Vec<process::CommandSpec>>,
    }

    impl CommandRunner for ProbeRunner {
        fn resolve_tool(&self, tool: &tools::ToolSpec) -> io::Result<tools::ResolvedTool> {
            Ok(tools::ResolvedTool {
                name: tool.name.to_string(),
                path: format!("/opt/bin/{}", tool.name),
                source: tools::ToolSource::Path,
                version: None,
                launch_program: "/opt/bin/wrapper".to_string(),
                launch_args: vec![tool.name.to_string()],
            })
        }

        fn run(&self, command: &process::CommandSpec) -> io::Result<process::CommandOutput> {
            self.commands.borrow_mut().push(command.clone());
            Ok(process::CommandOutput {
                status_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    #[test]
    fn json_error_emission_ignores_broken_pipe() {
        let mut stderr = Vec::new();
        let exit_code = run_cli_to_writers(
            [
                "hotlap",
                "plumbing",
                "summarize",
                "--json",
                "/nonexistent/hotlap-broken-pipe-dir",
            ],
            BrokenPipeWriter,
            &mut stderr,
        )
        .expect("broken pipe during JSON error emission should not fail");
        assert_eq!(exit_code, 0);
    }

    #[test]
    fn offcpu_probes_use_resolved_launcher_and_shared_bpftrace_program() {
        let runner = ProbeRunner {
            commands: RefCell::new(Vec::new()),
        };
        probe_perf_sched(&runner).expect("perf probe");
        probe_bpftrace_offcpu(&runner).expect("bpftrace probe");

        let commands = runner.commands.borrow();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].program, "/opt/bin/wrapper");
        assert_eq!(commands[0].args[0], "perf");
        assert_eq!(commands[1].program, "/opt/bin/wrapper");
        assert_eq!(commands[1].args[0], "bpftrace");
        assert_eq!(
            commands[1].args[2],
            backends::offcpu::offcpu_bpftrace_program(1, true)
        );
    }
}
