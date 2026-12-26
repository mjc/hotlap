use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::capabilities::{STRACE_CAPABILITIES, validate_request_controls};
use crate::backends::{BackendResult, ProfileRequest, ProfileResult, ProfilerBackend};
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
        .args(["-f", "-ttt", "-T", "-e", "raw=execve,execveat", "-o"])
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
    collector_clarity: &'a crate::beam::diagnostics::CollectorAvailabilitySummary,
}

pub(super) fn write_syscalls(
    layout: &ArtifactLayout,
    totals: &crate::parsers::strace::StraceSummary,
) -> BackendResult<()> {
    let clarity = crate::beam::diagnostics::CollectorAvailabilitySummary::strace_syscalls();
    write_syscalls_with_clarity(layout, totals, &clarity)
}

pub(super) fn write_syscalls_with_clarity(
    layout: &ArtifactLayout,
    totals: &crate::parsers::strace::StraceSummary,
    collector_clarity: &crate::beam::diagnostics::CollectorAvailabilitySummary,
) -> BackendResult<()> {
    std::fs::write(layout.summary_txt(), render_strace_summary_text(totals))?;
    let summary = SyscallProfileSummary {
        totals,
        syscalls: rank_syscalls(totals, 20).syscalls,
        collector_clarity,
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
        if crate::beam::detect::command_contains_cookie_argument(&request.command) {
            return Err(
                "refusing to launch cookie-bearing command via strace because execve arguments are recorded into the raw trace"
                    .into(),
            );
        }
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        let tool_versions = resolve_required_tools(self.runner, &[STRACE])?;
        layout.prepare()?;

        let raw_strace = layout.raw_profile("strace");
        let command = build_strace_command(&raw_strace, request.command.clone()).capture_output();
        let output = self.runner.run(&command)?;
        crate::beam::detect::write_log(layout.stdout_log(), &output.stdout)?;
        crate::beam::detect::write_log(layout.stderr_log(), &output.stderr)?;
        std::fs::write(
            layout.command_txt(),
            format!(
                "{}\n",
                crate::beam::detect::safe_command_line(&request.command)
            ),
        )?;

        let recorder_failed = !output.succeeded_or_interrupted();
        if recorder_failed && !is_non_empty_file(&raw_strace) {
            let error = format!(
                "strace exited with {:?}: {}",
                output.status_code,
                String::from_utf8_lossy(&output.stderr)
            );
            crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"))?;
            return Err(error.into());
        }

        let raw_output = std::fs::read_to_string(&raw_strace)?;
        let summary = parse_strace_summary(&raw_output);
        write_syscalls(&layout, &summary)?;
        if recorder_failed {
            crate::beam::detect::write_log(
                layout.tool_errors_log(),
                format!(
                    "strace exited with {:?}: {}\n",
                    output.status_code,
                    String::from_utf8_lossy(&output.stderr).trim_end_matches('\n')
                ),
            )?;
        } else if !output.stderr.is_empty() {
            crate::beam::detect::write_log(layout.tool_errors_log(), &output.stderr)?;
        } else {
            crate::beam::detect::write_log(layout.tool_errors_log(), "")?;
        }

        let diagnostics = strace_diagnostics(recorder_failed, output.status_code);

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
        let completion = super::ProfileCompletion::from_recorder(
            output.status_code,
            self.runner.cancellation_signal(),
        );
        crate::capture::CaptureRecord::from_strace(
            &manifest,
            summary.total_calls,
            summary.total_seconds,
            completion,
        )
        .publish_manifest_and_capture(&layout, &mut manifest)?;

        Ok(ProfileResult {
            layout,
            manifest,
            completion,
        })
    }
}

fn strace_diagnostics(recorder_failed: bool, status_code: Option<i32>) -> Vec<String> {
    let mut diagnostics = vec![
        "strace executed".to_string(),
        crate::beam::diagnostics::CollectorAvailabilitySummary::strace_syscalls().diagnostic_note,
    ];
    if recorder_failed {
        diagnostics.push(format!(
            "strace exited with {status_code:?}; raw trace artifacts were preserved"
        ));
    }
    diagnostics
}

fn validate_controls(request: &ProfileRequest) -> BackendResult<()> {
    validate_request_controls(request, STRACE_CAPABILITIES)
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
