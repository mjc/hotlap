use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::{BackendResult, ProfileRequest, ProfileResult, ProfilerBackend};
use crate::cli::{
    DEFAULT_PROFILE_DURATION_SECS, DEFAULT_SAMPLE_FREQUENCY, PerfCallGraph, PerfEvent, ProfileKind,
    SymbolizerKind,
};
use crate::manifest::{BackendName, RunManifest};
use crate::parsers::xctrace::{
    XctraceCpuProfile, render_cpu_profile_summary_text, visit_cpu_profile,
};
use crate::process::CommandRunner;
use crate::process::CommandSpec;
use crate::tools::{XCTRACE, resolve_required_tools};

pub const XCTRACE_PID_ENV: &str = "PYROCLAST_XCTRACE_TARGET_PID";

pub fn build_xctrace_record_command(
    trace_path: &Path,
    target_pid_path: &Path,
    profiled_command: impl IntoIterator<Item = String>,
) -> CommandSpec {
    launch(
        record_command(trace_path, "CPU Profiler"),
        target_pid_path,
        profiled_command,
    )
}

fn launch(
    command: CommandSpec,
    target_pid_path: &Path,
    profiled_command: impl IntoIterator<Item = String>,
) -> CommandSpec {
    command
        .args([
            "--launch".to_string(),
            "--".to_string(),
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("printf '%s\\n' \"$$\" > \"${XCTRACE_PID_ENV}\"; exec \"$@\""),
            "pyroclast-xctrace-launch".to_string(),
        ])
        .env(XCTRACE_PID_ENV, target_pid_path.display().to_string())
        .args(profiled_command)
        .interactive()
}

fn record_command(trace_path: &Path, template: &str) -> CommandSpec {
    CommandSpec::new("xctrace").recording().args([
        "record".to_string(),
        "--quiet".to_string(),
        "--template".to_string(),
        template.to_string(),
        "--output".to_string(),
        trace_path.display().to_string(),
        "--no-prompt".to_string(),
    ])
}

#[must_use]
pub fn build_xctrace_export_cpu_command(trace_path: &Path, output_xml: &Path) -> CommandSpec {
    export_command(
        trace_path,
        output_xml,
        "//table[@schema=\"cpu-profile\" or @schema=\"time-profile\"]",
    )
}

fn export_command(trace_path: &Path, output_xml: &Path, xpath: &str) -> CommandSpec {
    CommandSpec::new("xctrace").finalization().args([
        "export".to_string(),
        "--input".to_string(),
        trace_path.display().to_string(),
        "--output".to_string(),
        output_xml.display().to_string(),
        "--xpath".to_string(),
        xpath.to_string(),
    ])
}

pub struct MacosXctraceBackend<'a, R> {
    runner: &'a R,
}

impl<'a, R> MacosXctraceBackend<'a, R> {
    #[must_use]
    pub fn new(runner: &'a R) -> Self {
        Self { runner }
    }
}

impl<R> ProfilerBackend for MacosXctraceBackend<'_, R>
where
    R: CommandRunner,
{
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        layout.prepare()?;
        validate_controls(request)?;

        let trace_path = layout.raw_profile("xctrace.trace");
        let target_pid_path = layout.root().join("xctrace-target.pid");
        let (template, xpath) = match request.kind {
            ProfileKind::Cpu => ("CPU Profiler", None),
            ProfileKind::Latency => ("System Trace", Some(r#"//table[@schema="syscall"]"#)),
            ProfileKind::Offcpu | ProfileKind::Async => {
                ("System Trace", Some(r#"//table[@schema="thread-state"]"#))
            }
            ProfileKind::Memory => {
                return Err(
                    "macos_xctrace requires the native heap backend for memory profiles".into(),
                );
            }
        };
        let tool_versions = resolve_required_tools(self.runner, &[XCTRACE])?;
        let record_command = target_command(request, &trace_path, &target_pid_path, template);
        let xml_path = layout.raw_profile("xctrace.xml");
        let export = match xpath {
            Some(path) => export_command(&trace_path, &xml_path, path),
            None => build_xctrace_export_cpu_command(&trace_path, &xml_path),
        };
        let record_output =
            record_and_export(self.runner, request, &layout, &record_command, &export)?;
        let target_pid = match request.pid {
            Some(pid) => pid,
            None => std::fs::read_to_string(&target_pid_path)
                .map_err(|error| format!("could not read xctrace workload PID: {error}"))?
                .trim()
                .parse()
                .map_err(|error| format!("invalid xctrace workload PID: {error}"))?,
        };
        let weight_unit = summarize(
            request.kind,
            &std::fs::read_to_string(&xml_path)?,
            target_pid,
            &layout,
        )?;
        std::fs::write(layout.tool_errors_log(), "")?;

        let manifest = RunManifest {
            name: request.name.clone(),
            command: request.command.clone(),
            cwd: std::env::current_dir()?,
            profile_kind: request.kind,
            requested_backend: BackendName::MacosXctrace,
            actual_backend: BackendName::MacosXctrace,
            fallback_reason: None,
            platform: "macos".to_string(),
            started_at_unix_ms,
            ended_at_unix_ms: Some(unix_ms_now()),
            exit_status: record_output.status_code,
            requested_controls: request.requested_controls(),
            measurement: Some(crate::manifest::NativeMeasurement::Xctrace {
                template: template.into(),
                weight_unit,
            }),
            record_target: if request.pid.is_some() {
                "process"
            } else {
                "command"
            }
            .into(),
            duration_secs: request.pid.map(|_| request.duration_secs),
            tool_versions,
            artifacts: {
                let mut artifacts = layout.standard_manifest_artifacts();
                artifacts.push(trace_path);
                artifacts.push(xml_path);
                if request.kind == ProfileKind::Cpu {
                    artifacts.push(layout.stacks_folded());
                    artifacts.push(layout.flamegraph_svg());
                }
                artifacts
            },
            diagnostics: vec!["xctrace record/export executed".to_string()],
        };
        std::fs::write(layout.run_json(), serde_json::to_string_pretty(&manifest)?)?;

        Ok(ProfileResult {
            completion: super::ProfileCompletion::from_recorder(
                record_output.status_code,
                self.runner.cancellation_signal(),
            ),
            layout,
            manifest,
        })
    }
}

fn record_and_export(
    runner: &impl CommandRunner,
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    record_command: &CommandSpec,
    export: &CommandSpec,
) -> BackendResult<crate::process::CommandOutput> {
    let record_output = runner.run(record_command)?;
    std::fs::write(layout.stdout_log(), &record_output.stdout)?;
    std::fs::write(layout.stderr_log(), &record_output.stderr)?;
    std::fs::write(
        layout.command_txt(),
        request.pid.map_or_else(
            || format!("{}\n", request.command.join(" ")),
            |pid| format!("pid:{pid}\n"),
        ),
    )?;

    if record_output.status_code != Some(0) {
        let error = format!(
            "xctrace record exited with {:?}: {}",
            record_output.status_code,
            String::from_utf8_lossy(&record_output.stderr)
        );
        std::fs::write(layout.tool_errors_log(), format!("{error}\n"))?;
        return Err(error.into());
    }

    let export_output = runner.run(export)?;
    if export_output.status_code != Some(0) {
        let error = format!(
            "xctrace export exited with {:?}: {}",
            export_output.status_code,
            String::from_utf8_lossy(&export_output.stderr)
        );
        std::fs::write(layout.tool_errors_log(), format!("{error}\n"))?;
        return Err(error.into());
    }

    Ok(record_output)
}

fn target_command(
    request: &ProfileRequest,
    trace_path: &Path,
    target_pid_path: &Path,
    template: &str,
) -> CommandSpec {
    let record = record_command(trace_path, template);
    let record_command = if let Some(pid) = request.pid {
        record.args([
            "--time-limit".into(),
            format!("{}s", request.duration_secs),
            "--attach".into(),
            pid.to_string(),
        ])
    } else {
        launch(record, target_pid_path, request.command.clone())
    };
    if request.json {
        record_command.capture_output()
    } else {
        record_command
    }
}

fn summarize(
    kind: ProfileKind,
    xml: &str,
    pid: u32,
    layout: &ArtifactLayout,
) -> BackendResult<crate::parsers::xctrace::XctraceWeightUnit> {
    use crate::parsers::xctrace::{XctraceWeightUnit, parse_syscalls, parse_thread_states};
    match kind {
        ProfileKind::Cpu => {
            let cpu = fold_cpu(xml, pid)?;
            std::fs::write(layout.stacks_folded(), &cpu.folded)?;
            cpu.render(
                &layout.flamegraph_svg(),
                crate::flamegraph::INFERNO_DEFAULT_TITLE,
            )?;
            let profile = cpu.profile;
            std::fs::write(
                layout.summary_txt(),
                render_cpu_profile_summary_text(&profile),
            )?;
            std::fs::write(
                layout.summary_json(),
                format!("{}\n", serde_json::to_string_pretty(&profile)?),
            )?;
            Ok(profile.weight_unit)
        }
        ProfileKind::Latency => {
            super::strace::write_syscalls(layout, &parse_syscalls(xml, pid)?)?;
            Ok(XctraceWeightUnit::Nanoseconds)
        }
        ProfileKind::Offcpu | ProfileKind::Async => {
            let profile = parse_thread_states(xml, pid)?;
            std::fs::write(layout.summary_txt(), profile.text())?;
            std::fs::write(
                layout.summary_json(),
                serde_json::to_string_pretty(&profile)?,
            )?;
            Ok(XctraceWeightUnit::Nanoseconds)
        }
        ProfileKind::Memory => Err("unexpected xctrace heap profile".into()),
    }
}

pub(crate) struct FoldedCpu {
    profile: XctraceCpuProfile,
    pub(crate) folded: String,
    count_name: &'static str,
}

impl FoldedCpu {
    pub(crate) fn render(&self, output: &Path, title: &str) -> BackendResult<()> {
        let mut options = inferno::flamegraph::Options::default();
        self.count_name.clone_into(&mut options.count_name);
        title.clone_into(&mut options.title);
        let mut svg = Vec::new();
        inferno::flamegraph::from_reader(&mut options, self.folded.as_bytes(), &mut svg)?;
        std::fs::write(output, svg)?;
        Ok(())
    }
}

pub(crate) fn fold_cpu(xml: &str, pid: u32) -> BackendResult<FoldedCpu> {
    let mut stacks = BTreeMap::<String, (u64, u64)>::new();
    let mut total = 0_u64;
    let mut fractional = false;
    let profile = visit_cpu_profile(xml, Some(pid), |frames, raw| {
        let mut key = String::new();
        for frame in frames.iter().rev() {
            if !key.is_empty() {
                key.push(';');
            }
            crate::folded::append_escaped_spans(&mut key, frame, ":");
        }
        let (weight, samples) = stacks.entry(key).or_default();
        *samples += 1;
        // Native weights are integral. Older exports can contain fractional
        // weights, which Inferno cannot represent. Count samples in that case.
        if let Ok(value) = raw.parse::<u64>() {
            total = total.checked_add(value).ok_or("xctrace weight overflow")?;
            *weight += value;
        } else {
            fractional = true;
        }
        Ok(())
    })?;
    let mut folded = String::new();
    for (stack, (weight, samples)) in stacks {
        let count = if fractional { samples } else { weight };
        if count > 0 {
            writeln!(folded, "{stack} {count}")?;
        }
    }
    if folded.is_empty() {
        return Err("xctrace CPU samples have zero total weight".into());
    }
    let count_name = if fractional {
        "samples"
    } else {
        profile.weight_unit.as_str()
    };
    Ok(FoldedCpu {
        profile,
        folded,
        count_name,
    })
}

fn validate_controls(request: &ProfileRequest) -> BackendResult<()> {
    if request.threads_of_pid.is_some() || !request.tids.is_empty() {
        return Err("xctrace cannot attach to individual threads; use --pid".into());
    }
    if let Some(pid) = request.pid {
        if !request.command.is_empty() || pid == 0 || i32::try_from(pid).is_err() {
            return Err("xctrace attach requires a positive PID and no command".into());
        }
        if request.duration_secs == 0 {
            return Err("--duration-secs must be positive for xctrace attach".into());
        }
    } else {
        request.ensure_command_target("macos_xctrace")?;
    }
    if request.pid.is_some() && request.kind != ProfileKind::Cpu {
        return Err("xctrace attach requires CPU profiling".into());
    }
    // Shared CLI defaults select the native template, not equivalent perf settings.
    let unsupported = if request.frequency != DEFAULT_SAMPLE_FREQUENCY {
        Some("--frequency")
    } else if request.event != PerfEvent::Default {
        Some("--event")
    } else if request.call_graph != PerfCallGraph::Dwarf {
        Some("--call-graph")
    } else if request.kind == ProfileKind::Cpu && !request.symbols {
        Some("--no-symbols")
    } else if request.symbolizer != SymbolizerKind::RustAddr2line {
        Some("--symbolizer")
    } else if request.pid.is_none() && request.duration_secs != DEFAULT_PROFILE_DURATION_SECS {
        Some("--duration-secs")
    } else if request.offcpu_method.is_some() {
        Some("--offcpu-method")
    } else {
        None
    };
    if let Some(control) = unsupported {
        return Err(format!("macos_xctrace does not support overriding {control}; the selected template controls recording").into());
    }
    Ok(())
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}
