mod attach;
#[cfg(target_os = "linux")]
mod target;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::capabilities::{HEAPTRACK_CAPABILITIES, validate_request_controls};
use crate::backends::{BackendResult, ProfileRequest, ProfileResult, ProfilerBackend};
use crate::beam::detect::{classify_launch_hint, is_beam_image};
use crate::beam::memory::{DIRECT_EMULATOR_HINT, HeapCookieRedaction};
use crate::manifest::{BackendName, RunManifest};
use crate::parsers::heaptrack::render_heaptrack_summary_text;
use crate::process::CommandRunner;
use crate::process::CommandSpec;
use crate::summary::heap::summarize_heaptrack;
use crate::tools::{HEAPTRACK, HEAPTRACK_PRINT, resolve_required_tools};

/// Optional manifest artifact for a uniquely observed, instrumented BEAM launch.
/// Its contents are the positive OS PID in decimal followed by a newline.
pub const TARGET_PID_FILE: &str = "profile.raw.heaptrack-target.pid";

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

        let recording = record_launch(self.runner, request, &layout)?;
        let LaunchRecording {
            output,
            recorder_failed,
            diagnostics,
            artifacts,
            target_pid,
            heap_summary,
        } = recording;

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
            artifacts,
            diagnostics,
        };
        let completion = super::ProfileCompletion::from_recorder(
            output.status_code,
            self.runner.cancellation_signal(),
        );
        let mut capture =
            crate::capture::CaptureRecord::from_heaptrack(&manifest, &heap_summary, completion);
        if let Some(series) = capture.series.first_mut() {
            series.process.pid = target_pid;
            if recorder_failed || classify_launch_hint(&request.command).is_some() {
                series.coverage.status = crate::capture::CoverageStatus::Partial;
                series
                    .coverage
                    .notes
                    .extend(manifest.diagnostics.iter().skip(1).cloned());
            }
        }
        capture.publish_manifest_and_capture(&layout, &mut manifest)?;
        Ok(ProfileResult {
            layout,
            manifest,
            completion,
        })
    }
}

struct LaunchRecording {
    output: crate::process::CommandOutput,
    recorder_failed: bool,
    diagnostics: Vec<String>,
    artifacts: Vec<PathBuf>,
    target_pid: Option<u32>,
    heap_summary: crate::summary::heap::HeapProfileSummary,
}

#[allow(clippy::too_many_lines)]
fn record_launch(
    runner: &impl CommandRunner,
    request: &ProfileRequest,
    layout: &ArtifactLayout,
) -> BackendResult<LaunchRecording> {
    let launcher = classify_launch_hint(&request.command);
    let direct_beam = request
        .command
        .first()
        .is_some_and(|program| is_beam_image(program));
    let cookies = HeapCookieRedaction::new(&request.command);
    // A private, unique recorder path scopes /proc evidence to this invocation.
    // It also keeps opaque recordings with command-line cookies out of the run.
    let private = if cookies.sensitive() {
        Some(
            tempfile::Builder::new()
                .prefix("hotlap-heaptrack-")
                .tempdir()?,
        )
    } else if launcher.is_some() || direct_beam {
        Some(
            tempfile::Builder::new()
                .prefix(".heaptrack-")
                .tempdir_in(layout.root())?,
        )
    } else {
        None
    };
    let prefix = match &private {
        Some(dir) => dir.path().canonicalize()?.join("profile.raw.heaptrack"),
        None => layout.raw_profile("heaptrack"),
    };
    let command = build_heaptrack_command(&prefix, request.command.clone()).capture_output();
    std::fs::write(
        layout.command_txt(),
        format!(
            "{}\n",
            crate::beam::detect::safe_command_line(&request.command)
        ),
    )?;
    let run = || runner.run(&command);
    #[cfg(target_os = "linux")]
    let (output, evidence) = match verified_direct_emulator(&request.command) {
        Some(emulator) => target::record(&prefix, &emulator, run),
        None => (run(), TargetPidEvidence::default()),
    };
    #[cfg(not(target_os = "linux"))]
    let (output, evidence) = (run(), TargetPidEvidence::default());

    let cancellation_signal = runner.cancellation_signal();
    let recorder_status = output.as_ref().ok().and_then(|output| output.status_code);
    let mut diagnostics = vec!["heaptrack executed".to_owned()];
    if let Some(launcher) = launcher {
        let signal = if recorder_status == Some(141) {
            " Status 141 is consistent with SIGPIPE from a closed capture pipe."
        } else {
            ""
        };
        diagnostics.push(format!(
            "heaptrack ran a BEAM launcher ({}). Its preload hook initializes in the first image and clears its preload variables before later execs, so any launcher recording has unverified emulator coverage.{signal} {DIRECT_EMULATOR_HINT}",
            launcher.as_str()
        ));
    }
    let fail = |detail: &str| -> BackendResult<LaunchRecording> {
        let mut safe = cookies.text(detail);
        if let Some(guidance) = diagnostics.get(1) {
            safe.push('\n');
            safe.push_str(guidance);
        }
        crate::beam::detect::write_log(layout.tool_errors_log(), format!("{safe}\n"))?;
        Err(safe.into())
    };
    let output = match output {
        Ok(output) => output,
        Err(error) => return fail(&format!("heaptrack launch failed: {error}")),
    };
    cookies.write_log(layout.stdout_log(), &output.stdout)?;
    cookies.write_log(layout.stderr_log(), &output.stderr)?;
    let matching_cancel = matching_parent_cancellation(cancellation_signal, output.status_code);
    let recorder_failed = !output.succeeded_or_interrupted() && !matching_cancel;
    let raw = locate_heaptrack_output(&prefix);
    let mut artifacts = layout.standard_manifest_artifacts();
    // Preserve unambiguous raw bytes for diagnosis even if heaptrack_print fails.
    let raw = raw.and_then(|path| {
        if !cookies.sensitive() && private.is_some() {
            let published = layout.root().join(
                path.file_name()
                    .ok_or_else(|| std::io::Error::other("heaptrack artifact has no filename"))?,
            );
            std::fs::rename(path, &published)?;
            Ok(published)
        } else {
            Ok(path)
        }
    });
    let raw_is_missing = raw
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    let raw_output = match raw {
        Ok(raw) => raw,
        // An allowed cancellation still gets the existing finalization attempt.
        // A successful printer cannot make a missing artifact valid.
        Err(_) if raw_is_missing && matching_cancel => prefix,
        Err(error) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if recorder_failed {
                let mut detail = format!(
                    "heaptrack exited with {:?}: {}",
                    output.status_code,
                    stderr.trim_end()
                );
                if launcher.is_some()
                    || stderr.is_empty()
                    || error.kind() != std::io::ErrorKind::NotFound
                {
                    let _ = write!(detail, "\nNative allocation capture unavailable: {error}");
                }
                return fail(&detail);
            }
            return fail(&format!(
                "Native allocation capture unavailable (heaptrack status {:?}): {error}\n{stderr}",
                output.status_code
            ));
        }
    };
    if !cookies.sensitive() && !raw_is_missing {
        artifacts.push(raw_output.clone());
    }
    let preserve_nonzero_recording = cancellation_signal.is_none()
        && matches!(output.status_code, Some(1..=255))
        && output
            .status_code
            .is_some_and(|status| !is_cancellation_exit_status(status));
    if recorder_failed && !preserve_nonzero_recording {
        return fail(&format!(
            "heaptrack exited with {:?}: {}",
            output.status_code,
            String::from_utf8_lossy(&output.stderr).trim_end()
        ));
    }

    let print_output = match runner.run(&build_heaptrack_print_command(&raw_output)) {
        Ok(output) => output,
        Err(error) => return fail(&format!("heaptrack_print failed to run: {error}")),
    };
    let print_stderr = String::from_utf8_lossy(&print_output.stderr);
    if crate::parsers::heaptrack::has_multiple_debuggee_records(&print_stderr) {
        return fail(
            "Native allocation capture unavailable: heaptrack_print reported multiple debuggee records in one stream.",
        );
    }
    if print_output.status_code != Some(0) {
        return fail(&format!(
            "heaptrack_print exited with {:?}: {}\nNative allocation capture unavailable (heaptrack status {:?}).",
            print_output.status_code,
            print_stderr.trim_end(),
            output.status_code
        ));
    }
    if raw_is_missing {
        return fail(
            "Native allocation capture unavailable: heaptrack produced no nonempty recording before cancellation.",
        );
    }
    // Parse numeric metrics from raw heaptrack_print output before cookie value
    // replacement so a cookie equal to a common word (e.g. "allocation") cannot
    // break metric parsing; persisted logs and errors stay redacted.
    let mut summary = summarize_heaptrack(&String::from_utf8_lossy(&print_output.stdout));
    if summary.total_allocations.is_none() {
        return fail(
            "Native allocation capture unavailable: heaptrack_print did not report an allocation count.",
        );
    }
    if (launcher.is_some() || direct_beam) && summary.total_allocations == Some(0) {
        return fail(
            "Native allocation capture unavailable: heaptrack reported zero allocations for a BEAM launch. Check that the emulator loads libheaptrack_preload.",
        );
    }
    let partial_beam = launcher.is_some() || (recorder_failed && direct_beam);
    if partial_beam {
        summary.peak_heap_bytes = None;
        summary.leaked_bytes = None;
        summary.peak_rss_bytes = None;
        summary.runtime_seconds = None;
    }
    write_heaptrack_summary(layout, &summary, partial_beam)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut tool_errors = if recorder_failed {
        format!(
            "heaptrack exited with {:?}: {}\n",
            output.status_code,
            stderr.trim_end()
        )
    } else {
        stderr.into_owned()
    };
    if !print_stderr.is_empty() {
        tool_errors.push('\n');
        tool_errors.push_str(&print_stderr);
    }
    if recorder_failed {
        diagnostics.push(format!(
            "heaptrack exited with {:?}; observed allocation counts were preserved with partial coverage.",
            output.status_code
        ));
    }
    cookies.write_log(layout.tool_errors_log(), tool_errors.as_bytes())?;
    if cookies.sensitive() {
        diagnostics.push(
            "Raw allocation capture withheld because it can contain cookie arguments.".to_owned(),
        );
    }
    let target_pid = evidence.unique_pid();
    if let Some(pid) = target_pid {
        let path = layout.root().join(TARGET_PID_FILE);
        std::fs::write(&path, format!("{pid}\n"))?;
        artifacts.push(path);
    } else if direct_beam || launcher.is_some() {
        diagnostics.push("No unique profiled BEAM emulator PID was verified.".to_owned());
    }
    Ok(LaunchRecording {
        output,
        recorder_failed,
        diagnostics,
        artifacts,
        target_pid,
        heap_summary: summary,
    })
}

#[cfg(target_os = "linux")]
fn verified_direct_emulator(command: &[String]) -> Option<PathBuf> {
    let program = command.first().filter(|program| is_beam_image(program))?;
    let path = if program.contains('/') {
        PathBuf::from(program)
    } else {
        crate::tools::find_executable_on_path(program, std::env::var_os("PATH").as_deref())?
    };
    let path = path.canonicalize().ok()?;
    crate::beam::detect::is_verified_beam_executable(&path).then_some(path)
}

#[derive(Default)]
enum TargetPidEvidence {
    #[default]
    Missing,
    #[cfg(any(target_os = "linux", test))]
    Verified(crate::platform::ProcessIdentity),
    #[cfg(any(target_os = "linux", test))]
    Ambiguous,
}

impl TargetPidEvidence {
    #[cfg(any(target_os = "linux", test))]
    fn observe(&mut self, identity: &crate::platform::ProcessIdentity) {
        match self {
            Self::Missing => *self = Self::Verified(identity.clone()),
            Self::Verified(first)
                if first.pid != identity.pid || first.start_ticks != identity.start_ticks =>
            {
                *self = Self::Ambiguous;
            }
            _ => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn invalidate(&mut self) {
        *self = Self::Ambiguous;
    }

    const fn unique_pid(&self) -> Option<u32> {
        match self {
            #[cfg(any(target_os = "linux", test))]
            Self::Verified(identity) => Some(identity.pid),
            _ => None,
        }
    }
}

fn validate_controls(request: &ProfileRequest) -> BackendResult<()> {
    validate_request_controls(request, HEAPTRACK_CAPABILITIES)
}

fn write_heaptrack_summary(
    layout: &ArtifactLayout,
    heap_summary: &crate::summary::heap::HeapProfileSummary,
    partial_beam: bool,
) -> BackendResult<()> {
    let basic = crate::parsers::heaptrack::HeaptrackSummary {
        total_allocations: heap_summary.total_allocations,
        peak_heap_bytes: heap_summary.peak_heap_bytes,
    };
    let mut text = render_heaptrack_summary_text(&basic);
    if partial_beam {
        text.insert_str(
            0,
            "Partial native allocation recording. Emulator coverage is incomplete or unverified.\n",
        );
    }
    std::fs::write(layout.summary_txt(), text)?;
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(heap_summary)?),
    )?;
    Ok(())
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
    use std::io::{Error, ErrorKind};

    let directory = output_prefix
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let prefix = output_prefix
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    let mut candidates = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            (name == prefix
                || name
                    .strip_prefix(prefix)
                    .and_then(|suffix| suffix.strip_prefix('.'))
                    .is_some_and(is_heaptrack_suffix))
                && entry.file_type().is_ok_and(|ty| ty.is_file())
                && is_non_empty_file(&entry.path())
        });
    let first = candidates.next().ok_or_else(|| Error::new(ErrorKind::NotFound, "heaptrack produced no nonempty allocation recording. Check that the target loads libheaptrack_preload."))?;
    if candidates.next().is_some() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "multiple heaptrack recordings were produced; no single target recording can be selected",
        ));
    }
    Ok(first.path())
}

fn is_heaptrack_suffix(suffix: &str) -> bool {
    if matches!(suffix, "gz" | "zst") {
        return true;
    }
    suffix.rsplit_once('.').is_some_and(|(pid, compression)| {
        matches!(compression, "gz" | "zst")
            && !pid.is_empty()
            && pid.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::TargetPidEvidence;
    use crate::platform::ProcessIdentity;

    #[test]
    fn pid_evidence_requires_one_stable_observed_identity() {
        let mut evidence = TargetPidEvidence::default();
        let vm = ProcessIdentity {
            pid: 123,
            start_ticks: 10,
            uid: None,
        };
        assert_eq!(evidence.unique_pid(), None);
        evidence.observe(&vm);
        evidence.observe(&vm);
        assert_eq!(evidence.unique_pid(), Some(123));
        evidence.observe(&ProcessIdentity {
            pid: 456,
            ..vm.clone()
        });
        evidence.observe(&vm);
        assert_eq!(evidence.unique_pid(), None);

        let mut evidence = TargetPidEvidence::default();
        evidence.observe(&vm);
        evidence.observe(&ProcessIdentity {
            start_ticks: 20,
            ..vm
        });
        assert_eq!(evidence.unique_pid(), None);
    }
}
