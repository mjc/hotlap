use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::{BackendResult, ProfileRequest, ProfileResult, ProfilerBackend};
use crate::cli::{
    DEFAULT_PROFILE_DURATION_SECS, DEFAULT_SAMPLE_FREQUENCY, PerfCallGraph, PerfEvent,
    SymbolizerKind,
};
use crate::manifest::{BackendName, RunManifest};
use crate::parsers::strace::{parse_strace_summary, render_strace_summary_text};
use crate::process::CommandRunner;
use crate::process::CommandSpec;
use crate::summary::syscalls::{SyscallLatency, rank_syscalls};
use crate::tools::{STRACE, resolve_required_tools};

pub fn build_strace_command(
    output: &Path,
    profiled_command: impl IntoIterator<Item = String>,
) -> CommandSpec {
    CommandSpec::new("strace")
        .recording()
        .args(["-f", "-ttt", "-T", "-o"])
        .arg(output.display().to_string())
        .arg("--")
        .args(profiled_command)
        .interactive()
}

pub struct StraceBackend<'a, R> {
    runner: &'a R,
}

#[derive(serde::Serialize)]
struct SyscallProfileSummary<'a> {
    #[serde(flatten)]
    totals: &'a crate::parsers::strace::StraceSummary,
    syscalls: Vec<SyscallLatency>,
}

pub(super) fn write_syscalls(
    layout: &ArtifactLayout,
    totals: &crate::parsers::strace::StraceSummary,
) -> BackendResult<()> {
    std::fs::write(layout.summary_txt(), render_strace_summary_text(totals))?;
    let summary = SyscallProfileSummary {
        totals,
        syscalls: rank_syscalls(totals, 20).syscalls,
    };
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&summary)?),
    )?;
    Ok(())
}

impl<'a, R> StraceBackend<'a, R> {
    pub fn new(runner: &'a R) -> Self {
        Self { runner }
    }
}

impl<R> ProfilerBackend for StraceBackend<'_, R>
where
    R: CommandRunner,
{
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        validate_controls(request)?;
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        let tool_versions = resolve_required_tools(self.runner, &[STRACE])?;
        layout.prepare()?;

        let raw_strace = layout.raw_profile("strace");
        let command = build_strace_command(&raw_strace, request.command.clone()).capture_output();
        let output = self.runner.run(&command)?;
        std::fs::write(layout.stdout_log(), &output.stdout)?;
        std::fs::write(layout.stderr_log(), &output.stderr)?;
        std::fs::write(
            layout.command_txt(),
            format!("{}\n", request.command.join(" ")),
        )?;

        let recorder_failed = !output.succeeded_or_interrupted();
        if recorder_failed && !is_non_empty_file(&raw_strace) {
            let error = format!(
                "strace exited with {:?}: {}",
                output.status_code,
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::write(layout.tool_errors_log(), format!("{error}\n"))?;
            return Err(error.into());
        }

        let raw_output = std::fs::read_to_string(&raw_strace)?;
        let summary = parse_strace_summary(&raw_output);
        write_syscalls(&layout, &summary)?;
        if recorder_failed {
            std::fs::write(
                layout.tool_errors_log(),
                format!(
                    "strace exited with {:?}: {}\n",
                    output.status_code,
                    String::from_utf8_lossy(&output.stderr).trim_end_matches('\n')
                ),
            )?;
        } else if !output.stderr.is_empty() {
            std::fs::write(layout.tool_errors_log(), &output.stderr)?;
        } else {
            std::fs::write(layout.tool_errors_log(), "")?;
        }

        let mut diagnostics = vec!["strace executed".to_string()];
        if recorder_failed {
            diagnostics.push(format!(
                "strace exited with {:?}; raw trace artifacts were preserved",
                output.status_code
            ));
        }

        let mut manifest = RunManifest {
            name: request.name.clone(),
            command: request.command.clone(),
            cwd: std::env::current_dir()?,
            profile_kind: request.kind,
            requested_backend: BackendName::Strace,
            actual_backend: BackendName::Strace,
            fallback_reason: None,
            platform: std::env::consts::OS.to_string(),
            started_at_unix_ms,
            ended_at_unix_ms: Some(unix_ms_now()),
            exit_status: output.status_code,
            requested_controls: request.requested_controls(),
            measurement: None,
            record_target: "command".to_string(),
            duration_secs: None,
            tool_versions,
            artifacts: {
                let mut artifacts = layout.standard_manifest_artifacts();
                artifacts.push(raw_strace);
                artifacts
            },
            diagnostics,
        };
        crate::capture::CaptureRecord::record_artifact(&mut manifest, &layout);
        std::fs::write(layout.run_json(), serde_json::to_string_pretty(&manifest)?)?;
        crate::capture::CaptureRecord::from_strace(&manifest, summary.total_calls)
            .write_to_path(&layout.capture_json())?;

        Ok(ProfileResult {
            completion: super::ProfileCompletion::from_recorder(
                output.status_code,
                self.runner.cancellation_signal(),
            ),
            layout,
            manifest,
        })
    }
}

fn validate_controls(request: &ProfileRequest) -> BackendResult<()> {
    request.ensure_command_target("strace")?;
    let unsupported = if request.frequency != DEFAULT_SAMPLE_FREQUENCY {
        Some("--frequency")
    } else if request.event != PerfEvent::Default {
        Some("--event")
    } else if request.call_graph != PerfCallGraph::Dwarf {
        Some("--call-graph")
    } else if request.symbols {
        Some("--symbols")
    } else if request.symbolizer != SymbolizerKind::RustAddr2line {
        Some("--symbolizer")
    } else if request.duration_secs != DEFAULT_PROFILE_DURATION_SECS {
        Some("--duration-secs")
    } else if request.offcpu_method.is_some() {
        Some("--offcpu-method")
    } else {
        None
    };
    if let Some(control) = unsupported {
        return Err(format!("strace does not support overriding {control}").into());
    }
    Ok(())
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}
