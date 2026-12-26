mod attach;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::capabilities::{HEAPTRACK_CAPABILITIES, validate_request_controls};
use crate::backends::{BackendResult, ProfileRequest, ProfileResult, ProfilerBackend};
use crate::manifest::{BackendName, RunManifest};
use crate::parsers::heaptrack::{parse_heaptrack_summary, render_heaptrack_summary_text};
use crate::process::CommandRunner;
use crate::process::CommandSpec;
use crate::summary::heap::summarize_heaptrack;
use crate::tools::{HEAPTRACK, HEAPTRACK_PRINT, resolve_required_tools};

pub fn build_heaptrack_command(
    output_prefix: &Path,
    profiled_command: impl IntoIterator<Item = String>,
) -> CommandSpec {
    CommandSpec::new("heaptrack")
        .recording()
        .arg("--record-only")
        .arg("-o")
        .arg(output_prefix.display().to_string())
        .args(profiled_command)
        .interactive()
}

#[must_use]
pub fn build_heaptrack_print_command(raw_output: &Path) -> CommandSpec {
    CommandSpec::new("heaptrack_print")
        .finalization()
        .arg(raw_output.display().to_string())
}

pub struct HeaptrackBackend<'a, R> {
    runner: &'a R,
}

impl<'a, R> HeaptrackBackend<'a, R> {
    #[must_use]
    pub fn new(runner: &'a R) -> Self {
        Self { runner }
    }
}

impl<R> ProfilerBackend for HeaptrackBackend<'_, R>
where
    R: CommandRunner,
{
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        validate_controls(request)?;
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        if request.pid.is_some() {
            return attach::profile_attach(self.runner, request, &layout, started_at_unix_ms);
        }
        let tool_versions = resolve_required_tools(self.runner, &[HEAPTRACK, HEAPTRACK_PRINT])?;
        layout.prepare()?;

        let raw_heaptrack = layout.raw_profile("heaptrack");
        let command =
            build_heaptrack_command(&raw_heaptrack, request.command.clone()).capture_output();
        let output = self.runner.run(&command)?;
        // Snapshot cancellation at recorder return; this only permits artifact
        // finalization and does not classify the workload's exit status.
        let recorder_cancellation_signal = self.runner.cancellation_signal();
        crate::beam::detect::write_log(layout.stdout_log(), &output.stdout)?;
        crate::beam::detect::write_log(layout.stderr_log(), &output.stderr)?;
        std::fs::write(
            layout.command_txt(),
            format!(
                "{}\n",
                crate::beam::detect::safe_command_line(&request.command)
            ),
        )?;

        let matching_parent_cancellation =
            matching_parent_cancellation(recorder_cancellation_signal, output.status_code);
        let recorder_failed = !output.succeeded_or_interrupted() && !matching_parent_cancellation;
        let raw_output = locate_heaptrack_output(&raw_heaptrack)?;
        let preserve_nonzero_recording = recorder_cancellation_signal.is_none()
            && matches!(output.status_code, Some(1..=255))
            && output
                .status_code
                .is_some_and(|status| !is_cancellation_exit_status(status))
            && is_non_empty_file(&raw_output);
        if recorder_failed && !preserve_nonzero_recording {
            let error = format!(
                "heaptrack exited with {:?}: {}",
                output.status_code,
                String::from_utf8_lossy(&output.stderr)
            );
            crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"))?;
            return Err(error.into());
        }

        let print_output = self
            .runner
            .run(&build_heaptrack_print_command(&raw_output))?;
        if print_output.status_code != Some(0) {
            let error = format!(
                "heaptrack_print exited with {:?}: {}",
                print_output.status_code,
                String::from_utf8_lossy(&print_output.stderr)
            );
            crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"))?;
            return Err(error.into());
        }

        let heap_summary = write_heaptrack_summary(&layout, &print_output.stdout)?;
        write_tool_errors(&layout, output.status_code, &output.stderr, recorder_failed)?;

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
            ended_at_unix_ms: Some(unix_ms_now()),
            exit_status: output.status_code,
            requested_controls: request.requested_controls(),
            measurement: None,
            record_target: "command".to_string(),
            duration_secs: None,
            tool_versions,
            artifacts: {
                let mut artifacts = layout.standard_manifest_artifacts();
                artifacts.push(raw_output);
                artifacts
            },
            diagnostics: heaptrack_diagnostics(
                output.status_code,
                recorder_failed,
                crate::beam::detect::classify_launch_hint(&request.command).is_some(),
            ),
        };
        let completion = super::ProfileCompletion::from_recorder(
            output.status_code,
            self.runner.cancellation_signal(),
        );
        crate::capture::CaptureRecord::from_heaptrack(&manifest, &heap_summary, completion)
            .publish_manifest_and_capture(&layout, &mut manifest)?;

        Ok(ProfileResult {
            layout,
            manifest,
            completion,
        })
    }
}

fn validate_controls(request: &ProfileRequest) -> BackendResult<()> {
    validate_request_controls(request, HEAPTRACK_CAPABILITIES)
}

fn write_heaptrack_summary(
    layout: &ArtifactLayout,
    output: &[u8],
) -> BackendResult<crate::summary::heap::HeapProfileSummary> {
    let summary_text = crate::beam::detect::redact_lines(&String::from_utf8_lossy(output));
    let summary = parse_heaptrack_summary(&summary_text);
    let heap_summary = summarize_heaptrack(&summary_text);
    std::fs::write(
        layout.summary_txt(),
        render_heaptrack_summary_text(&summary),
    )?;
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&heap_summary)?),
    )?;
    Ok(heap_summary)
}

fn write_tool_errors(
    layout: &ArtifactLayout,
    status_code: Option<i32>,
    stderr: &[u8],
    recorder_failed: bool,
) -> std::io::Result<()> {
    if recorder_failed {
        crate::beam::detect::write_log(
            layout.tool_errors_log(),
            format!(
                "heaptrack exited with {status_code:?}: {}\n",
                String::from_utf8_lossy(stderr).trim_end_matches('\n')
            ),
        )
    } else if !stderr.is_empty() {
        crate::beam::detect::write_log(layout.tool_errors_log(), stderr)
    } else {
        crate::beam::detect::write_log(layout.tool_errors_log(), "")
    }
}

fn heaptrack_diagnostics(
    status_code: Option<i32>,
    recorder_failed: bool,
    beam_launcher: bool,
) -> Vec<String> {
    let mut diagnostics = vec!["heaptrack executed".to_string()];
    if recorder_failed {
        diagnostics.push(format!(
            "heaptrack exited with {status_code:?}; raw heaptrack artifacts were preserved"
        ));
        if status_code == Some(141) && beam_launcher {
            diagnostics.push(
                "heaptrack exited with 141 (SIGPIPE) while profiling a BEAM launcher; the allocation recording is incomplete and must not be treated as a completed workload profile. Launch the verified OTP emulator directly with `heaptrack --record-only -o <prefix> env BINDIR=<bindir> ROOTDIR=<rootdir> PROGNAME=<progname> EMU=beam <bindir>/beam.smp <emu_args>` using values from `erl -emu_args_exit`.".to_string(),
            );
        }
    }
    diagnostics
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

#[cfg(unix)]
fn is_cancellation_exit_status(status: i32) -> bool {
    status == 128 + libc::SIGINT || status == 128 + libc::SIGTERM
}

#[cfg(not(unix))]
const fn is_cancellation_exit_status(_status: i32) -> bool {
    false
}

#[cfg(unix)]
fn matching_parent_cancellation(signal: Option<i32>, status: Option<i32>) -> bool {
    match (signal, status) {
        (Some(libc::SIGINT), Some(status)) => status == 128 + libc::SIGINT,
        (Some(libc::SIGTERM), Some(status)) => status == 128 + libc::SIGTERM,
        _ => false,
    }
}

#[cfg(not(unix))]
const fn matching_parent_cancellation(_signal: Option<i32>, _status: Option<i32>) -> bool {
    false
}

fn locate_heaptrack_output(output_prefix: &Path) -> std::io::Result<PathBuf> {
    if output_prefix.is_file() {
        return Ok(output_prefix.to_path_buf());
    }

    let Some(directory) = output_prefix.parent() else {
        return Ok(output_prefix.to_path_buf());
    };
    let Some(prefix_name) = output_prefix.file_name().and_then(std::ffi::OsStr::to_str) else {
        return Ok(output_prefix.to_path_buf());
    };

    std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with(prefix_name))
        })
        .map_or_else(|| Ok(output_prefix.to_path_buf()), Ok)
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::heaptrack_diagnostics;

    #[test]
    fn sigpipe_on_beam_launcher_marks_profile_incomplete_and_names_explicit_route() {
        let diagnostics = heaptrack_diagnostics(Some(141), true, true).join("\n");
        assert!(diagnostics.contains("SIGPIPE"));
        assert!(diagnostics.contains("recording is incomplete"));
        assert!(diagnostics.contains("beam.smp"));
        assert!(diagnostics.contains("erl -emu_args_exit"));
        assert!(!diagnostics.contains("heaptrack-beam.sh"));
        assert!(
            !heaptrack_diagnostics(Some(141), true, false)
                .join("\n")
                .contains("recording is incomplete")
        );
    }
}
