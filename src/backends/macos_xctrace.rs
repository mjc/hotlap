use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::{
    BackendResult, ProfileRequest, ProfileResult, ProfilerBackend, WorkloadOutcome,
};
use crate::cli::ProfileKind;
use crate::manifest::{BackendName, RunManifest};
use crate::parsers::xctrace::{SampleLocation, XctraceCpuProfile, visit_cpu_profile};
use crate::process::CommandRunner;
use crate::process::CommandSpec;
use crate::tools::{XCTRACE, resolve_required_tools};

pub fn build_xctrace_record_command(
    trace_path: &Path,
    profiled_command: impl IntoIterator<Item = String>,
) -> CommandSpec {
    launch(record_command(trace_path, "CPU Profiler"), profiled_command)
}

fn launch(command: CommandSpec, profiled_command: impl IntoIterator<Item = String>) -> CommandSpec {
    command
        .args(["--target-stdout", "-", "--launch", "--"])
        .args(profiled_command)
        .interactive()
}

fn launched_target(
    runner: &impl CommandRunner,
    trace: &Path,
    limit_launch: bool,
) -> BackendResult<(u32, WorkloadOutcome)> {
    let output = runner.run(
        &CommandSpec::new("xctrace")
            .finalization()
            .args(["export", "--input"])
            .arg(trace.display().to_string())
            .arg("--toc"),
    )?;
    if output.status_code != Some(0) {
        return Err(format!(
            "xctrace metadata export failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let document = roxmltree::Document::parse(std::str::from_utf8(&output.stdout)?)?;
    let mut targets = document.descendants().filter(|n| {
        n.has_tag_name("process")
            && n.attribute("type") == Some("launched")
            && n.parent().is_some_and(|p| p.has_tag_name("target"))
    });
    let target = targets
        .next()
        .ok_or("xctrace metadata has no launched target")?;
    if targets.next().is_some() {
        return Err("ambiguous launched targets in xctrace metadata".into());
    }
    let pid = target
        .attribute("pid")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v > 0)
        .ok_or("invalid launched PID in xctrace metadata")?;
    let status = target
        .attribute("return-exit-status")
        .map(str::parse)
        .transpose()?;
    let timed_out = document
        .descendants()
        .any(|n| n.has_tag_name("end-reason") && n.text() == Some("Time limit reached"));
    // On a normal timeout xctrace can report a killed target and a nonzero
    // recorder status. Only the trace metadata confirms the cause.
    let workload = if limit_launch && timed_out {
        WorkloadOutcome::DurationLimited
    } else {
        status.map_or(WorkloadOutcome::Unobserved, WorkloadOutcome::Completed)
    };
    Ok((pid, workload))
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
    limit_launch: bool,
}

impl<'a, R> MacosXctraceBackend<'a, R> {
    #[must_use]
    pub fn new(runner: &'a R) -> Self {
        Self {
            runner,
            limit_launch: false,
        }
    }

    pub(crate) fn for_dual_capture(runner: &'a R) -> Self {
        Self {
            runner,
            limit_launch: true,
        }
    }
}

impl<R> ProfilerBackend for MacosXctraceBackend<'_, R>
where
    R: CommandRunner,
{
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        validate_controls(request, self.limit_launch)?;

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
        layout.prepare()?;
        let trace_path = layout.raw_profile("xctrace.trace");
        let target_pid_path = layout.root().join("xctrace-target.pid");
        let record_command = target_command(request, &trace_path, template, self.limit_launch);
        let xml_path = layout.raw_profile("xctrace.xml");
        let export = match xpath {
            Some(path) => export_command(&trace_path, &xml_path, path),
            None => build_xctrace_export_cpu_command(&trace_path, &xml_path),
        };
        let record_output =
            record_and_export(self.runner, request, &layout, &record_command, &export)?;
        let switch_xml_path =
            export_switch_samples(self.runner, &layout, &trace_path, request.kind)?;
        let (target_pid, workload) = if let Some(pid) = request.pid {
            (pid, WorkloadOutcome::Unobserved)
        } else {
            let target = launched_target(self.runner, &trace_path, self.limit_launch)?;
            std::fs::write(&target_pid_path, format!("{}\n", target.0))?;
            target
        };
        let completion = super::ProfileCompletion {
            workload,
            recorder_status: record_output.status_code,
            cancellation_signal: self.runner.cancellation_signal(),
        };
        let switch_xml = switch_xml_path
            .as_deref()
            .map(std::fs::read_to_string)
            .transpose()?;
        let (weight_unit, wrote_flamegraph, capture_stats) = summarize(
            request,
            &std::fs::read_to_string(&xml_path)?,
            switch_xml.as_deref(),
            target_pid,
            &layout,
        )?;
        crate::beam::detect::write_log(layout.tool_errors_log(), "")?;

        let mut manifest = RunManifest {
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
            exit_status: match workload {
                WorkloadOutcome::Unobserved => record_output.status_code,
                _ => workload.exit_status(),
            },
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
            duration_secs: (request.pid.is_some() || self.limit_launch)
                .then_some(request.duration_secs),
            tool_versions,
            artifacts: collect_manifest_artifacts(
                &layout,
                request,
                trace_path,
                xml_path,
                target_pid_path,
                switch_xml_path,
                wrote_flamegraph,
            ),
            diagnostics: xctrace_diagnostics(request.kind),
        };
        write_xctrace_manifest_and_capture(&layout, &mut manifest, &capture_stats, completion)?;

        Ok(ProfileResult {
            layout,
            manifest,
            completion,
        })
    }
}

fn write_xctrace_manifest_and_capture(
    layout: &ArtifactLayout,
    manifest: &mut RunManifest,
    capture_stats: &crate::capture::XctraceCaptureStats,
    completion: super::ProfileCompletion,
) -> BackendResult<()> {
    if capture_stats.beam_image {
        let target_pid = capture_stats.pid;
        manifest.diagnostics.push(format!("BEAM emulator image observed in xctrace samples for PID {target_pid}. Anonymous JIT frames retain their native weights."));
    }
    crate::capture::CaptureRecord::from_xctrace(manifest, capture_stats, completion)
        .publish_manifest_and_capture(layout, manifest)?;
    Ok(())
}

fn xctrace_diagnostics(kind: ProfileKind) -> Vec<String> {
    let mut diagnostics = vec!["xctrace record/export executed".to_string()];
    if kind == ProfileKind::Async {
        diagnostics.push(format!(
            "scope: {} ({})",
            super::ASYNC_OS_THREADS_SCOPE,
            super::ASYNC_OS_THREADS_SCOPE_NOTE
        ));
    }
    match kind {
        ProfileKind::Offcpu | ProfileKind::Async => {
            diagnostics.push(
                crate::beam::diagnostics::CollectorAvailabilitySummary::macos_xctrace_thread_state(
                )
                .diagnostic_note,
            );
        }
        ProfileKind::Latency => {
            diagnostics.push(
                crate::beam::diagnostics::CollectorAvailabilitySummary::macos_xctrace_syscalls()
                    .diagnostic_note,
            );
        }
        ProfileKind::Cpu | ProfileKind::Memory => {}
    }
    diagnostics
}

fn collect_manifest_artifacts(
    layout: &ArtifactLayout,
    request: &ProfileRequest,
    trace_path: std::path::PathBuf,
    xml_path: std::path::PathBuf,
    target_pid_path: std::path::PathBuf,
    switch_xml_path: Option<std::path::PathBuf>,
    wrote_flamegraph: bool,
) -> Vec<std::path::PathBuf> {
    let mut artifacts = layout.standard_manifest_artifacts();
    artifacts.push(trace_path);
    artifacts.push(xml_path);
    if request.pid.is_none() {
        artifacts.push(target_pid_path);
    }
    if let Some(path) = switch_xml_path {
        artifacts.push(path);
    }
    if matches!(
        request.kind,
        ProfileKind::Cpu | ProfileKind::Offcpu | ProfileKind::Async
    ) {
        artifacts.push(layout.stacks_folded());
        if wrote_flamegraph {
            artifacts.push(layout.flamegraph_svg());
            if layout.flamegraph_html().is_file() {
                artifacts.push(layout.flamegraph_html());
            }
        }
    }
    artifacts
}

fn export_switch_samples(
    runner: &impl CommandRunner,
    layout: &ArtifactLayout,
    trace_path: &Path,
    kind: ProfileKind,
) -> BackendResult<Option<std::path::PathBuf>> {
    if !matches!(kind, ProfileKind::Offcpu | ProfileKind::Async) {
        return Ok(None);
    }
    let path = layout.raw_profile("xctrace-context-switch-sample.xml");
    let switch_export = export_command(
        trace_path,
        &path,
        r#"//table[@schema="context-switch-sample"]"#,
    );
    let switch_output = runner.run(&switch_export)?;
    if switch_output.status_code != Some(0) {
        let error = format!(
            "xctrace export exited with {:?}: {}",
            switch_output.status_code,
            String::from_utf8_lossy(&switch_output.stderr)
        );
        crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"))?;
        return Err(error.into());
    }
    Ok(Some(path))
}

fn record_and_export(
    runner: &impl CommandRunner,
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    record_command: &CommandSpec,
    export: &CommandSpec,
) -> BackendResult<crate::process::CommandOutput> {
    let record_output = runner.run(record_command)?;
    crate::beam::detect::write_log(layout.stdout_log(), &record_output.stdout)?;
    crate::beam::detect::write_log(layout.stderr_log(), &record_output.stderr)?;
    std::fs::write(
        layout.command_txt(),
        request.pid.map_or_else(
            || {
                format!(
                    "{}\n",
                    crate::beam::detect::safe_command_line(&request.command)
                )
            },
            |pid| format!("pid:{pid}\n"),
        ),
    )?;

    let export_output = runner.run(export)?;
    if export_output.status_code != Some(0) {
        let error = format!(
            "xctrace export exited with {:?}: {}",
            export_output.status_code,
            String::from_utf8_lossy(&export_output.stderr)
        );
        crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"))?;
        return Err(error.into());
    }

    if record_output.status_code != Some(0) && !record_output.stderr.is_empty() {
        crate::beam::detect::write_log(layout.tool_errors_log(), &record_output.stderr)?;
    }
    Ok(record_output)
}

fn target_command(
    request: &ProfileRequest,
    trace_path: &Path,
    template: &str,
    limit_launch: bool,
) -> CommandSpec {
    let mut record = record_command(trace_path, template);
    if request.pid.is_some() || limit_launch {
        record = record
            .arg("--time-limit")
            .arg(format!("{}s", request.duration_secs));
    }
    let record_command = if let Some(pid) = request.pid {
        record.arg("--attach").arg(pid.to_string())
    } else {
        let mut args = request.command.clone();
        if let Some(program) = args.first_mut()
            && !program.contains('/')
            && let Some(path) =
                crate::tools::find_executable_on_path(program, std::env::var_os("PATH").as_deref())
        {
            *program = path.display().to_string();
        }
        launch(record, args)
    };
    record_command.capture_output()
}

fn flamegraph_title(request: &ProfileRequest, pid: u32) -> String {
    let prefix = match request.kind {
        ProfileKind::Cpu => "CPU profile",
        ProfileKind::Offcpu => "Off-CPU time",
        ProfileKind::Async => "OS worker threads",
        ProfileKind::Memory | ProfileKind::Latency => return "Flame Graph".to_owned(),
    };
    if let Some(program) = request.command.first() {
        let name = Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(program);
        if !name.is_empty() {
            return format!("{prefix} · {name}");
        }
    }
    if request.pid.is_some() {
        return format!("{prefix} · PID {pid}");
    }
    prefix.to_owned()
}

fn summarize(
    request: &ProfileRequest,
    xml: &str,
    switch_xml: Option<&str>,
    pid: u32,
    layout: &ArtifactLayout,
) -> BackendResult<(
    crate::parsers::xctrace::XctraceWeightUnit,
    bool,
    crate::capture::XctraceCaptureStats,
)> {
    use crate::parsers::xctrace::{
        XctraceWeightUnit, parse_syscalls, parse_thread_states, parse_thread_states_with_stacks,
    };
    let kind = request.kind;
    let title = flamegraph_title(request, pid);
    match kind {
        ProfileKind::Cpu => summarize_cpu(kind, xml, pid, layout, &title),
        ProfileKind::Latency => {
            let (syscalls, total_duration_ns) = parse_syscalls(xml, pid)?;
            let total_calls = syscalls.total_calls;
            let total_seconds = syscalls.total_seconds;
            let clarity =
                crate::beam::diagnostics::CollectorAvailabilitySummary::macos_xctrace_syscalls();
            super::strace::write_syscalls_with_clarity(layout, &syscalls, &clarity)?;
            let stats = crate::capture::XctraceCaptureStats {
                pid,
                observed_records: Some(total_calls),
                total_value: Some(total_calls),
                syscall_total_seconds: Some(total_seconds),
                syscall_total_ns: Some(total_duration_ns),
                ..crate::capture::XctraceCaptureStats::default()
            };
            Ok((XctraceWeightUnit::Nanoseconds, false, stats))
        }
        ProfileKind::Offcpu | ProfileKind::Async => {
            let profile = match switch_xml {
                Some(switch_xml) => parse_thread_states_with_stacks(xml, switch_xml, pid)?,
                None => parse_thread_states(xml, pid)?,
            };
            let mut wrote_flamegraph = false;
            let mut stats = crate::capture::XctraceCaptureStats {
                pid,
                observed_records: u64::try_from(profile.boundaries.charged_blocked.intervals).ok(),
                total_value: Some(profile.total_blocked_ns),
                ..crate::capture::XctraceCaptureStats::default()
            };
            if let Some(report) = &profile.blocked_stacks {
                stats.blocked_unit = Some(report.unit);
                stats.total_value = Some(report.folded_total_ns);
                stats.observed_records = u64::try_from(
                    report
                        .attributed_intervals
                        .saturating_add(report.unattributed_intervals),
                )
                .ok();
                stats.blocked_attributed_ns = Some(report.attributed_ns);
                stats.blocked_unattributed_ns = Some(report.unattributed_ns);
                stats.blocked_attributed_intervals = Some(report.attributed_intervals);
                stats.blocked_unattributed_intervals = Some(report.unattributed_intervals);
                stats.blocked_conflicting_state_intervals = report.conflicting_state.intervals;
                stats.blocked_conflicting_stack_intervals = report.conflicting_stack.intervals;
                stats.blocked_duplicate_collisions = report.duplicate_switch_out_collisions;
                std::fs::write(layout.stacks_folded(), &report.folded)?;
                if !report.folded.is_empty() {
                    write_flamegraph_svg(
                        &report.folded,
                        report.unit,
                        &title,
                        &layout.flamegraph_svg(),
                    )?;
                    wrote_flamegraph = true;
                }
            }
            let mut summary_text = profile.text();
            let mut summary_json = serde_json::to_value(&profile)?;
            summary_json["collector_clarity"] = serde_json::to_value(
                crate::beam::diagnostics::CollectorAvailabilitySummary::macos_xctrace_thread_state(
                ),
            )?;
            if kind == ProfileKind::Async {
                summary_text = format!(
                    "scope: {} ({})\n{}",
                    super::ASYNC_OS_THREADS_SCOPE,
                    super::ASYNC_OS_THREADS_SCOPE_NOTE,
                    summary_text
                );
                summary_json["scope"] = super::ASYNC_OS_THREADS_SCOPE.into();
                summary_json["scope_note"] = super::ASYNC_OS_THREADS_SCOPE_NOTE.into();
            }
            std::fs::write(layout.summary_txt(), summary_text)?;
            std::fs::write(
                layout.summary_json(),
                format!("{}\n", serde_json::to_string_pretty(&summary_json)?),
            )?;
            Ok((XctraceWeightUnit::Nanoseconds, wrote_flamegraph, stats))
        }
        ProfileKind::Memory => Err("unexpected xctrace heap profile".into()),
    }
}

fn summarize_cpu(
    kind: ProfileKind,
    xml: &str,
    pid: u32,
    layout: &ArtifactLayout,
    title: &str,
) -> BackendResult<(
    crate::parsers::xctrace::XctraceWeightUnit,
    bool,
    crate::capture::XctraceCaptureStats,
)> {
    let cpu = fold_cpu(xml, pid)?;
    std::fs::write(layout.stacks_folded(), &cpu.folded)?;
    cpu.render(&layout.flamegraph_svg(), title)?;
    let profile = crate::summary::xctrace::CpuSummary::new(
        &cpu.profile,
        &cpu.folded,
        pid,
        &cpu.locations,
        cpu.missing,
        cpu.count_name,
    );
    let mut summary_text = profile.text();
    let mut summary_json = serde_json::to_value(&profile)?;
    if kind == ProfileKind::Async {
        summary_text = format!(
            "scope: {} ({})\n{}",
            super::ASYNC_OS_THREADS_SCOPE,
            super::ASYNC_OS_THREADS_SCOPE_NOTE,
            summary_text
        );
        summary_json["scope"] = super::ASYNC_OS_THREADS_SCOPE.into();
        summary_json["scope_note"] = super::ASYNC_OS_THREADS_SCOPE_NOTE.into();
    }
    std::fs::write(layout.summary_txt(), summary_text)?;
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&summary_json)?),
    )?;
    let stats = crate::capture::XctraceCaptureStats {
        pid,
        beam_image: cpu.locations.iter().any(|loc| loc.beam_image),
        observed_records: Some(u64::try_from(cpu.locations.len()).unwrap_or(u64::MAX)),
        total_value: summary_json
            .get("total_count")
            .and_then(serde_json::Value::as_u64),
        missing_stacks: Some(u64::try_from(cpu.missing).unwrap_or(u64::MAX)),
        first_sample_ns: cpu.locations.iter().filter_map(|loc| loc.time).min(),
        last_sample_ns: cpu.locations.iter().filter_map(|loc| loc.time).max(),
        samples_fallback: cpu.count_name == "samples",
        blocked_unit: None,
        ..crate::capture::XctraceCaptureStats::default()
    };
    Ok((cpu.profile.weight_unit, true, stats))
}

fn write_flamegraph_svg(
    folded: &str,
    count_name: &str,
    title: &str,
    output: &Path,
) -> BackendResult<()> {
    let options = crate::flamegraph::render::RenderOptions {
        title: title.to_owned(),
        count_name: count_name.to_owned(),
        ..crate::flamegraph::render::RenderOptions::default()
    };
    let mut svg = Vec::new();
    crate::flamegraph::render::render_flamegraph_from_str(&options, folded, &mut svg)?;
    std::fs::write(output, svg)?;
    crate::flamegraph::write_flamegraph_html(output, title)?;
    Ok(())
}

pub(crate) struct FoldedCpu {
    profile: XctraceCpuProfile,
    locations: Vec<SampleLocation>,
    missing: usize,
    pub(crate) folded: String,
    count_name: &'static str,
}

impl FoldedCpu {
    pub(crate) fn render(&self, output: &Path, title: &str) -> BackendResult<()> {
        write_flamegraph_svg(&self.folded, self.count_name, title, output)
    }
}

pub(crate) fn fold_cpu(xml: &str, pid: u32) -> BackendResult<FoldedCpu> {
    let mut stacks = BTreeMap::<String, (u64, u64)>::new();
    let mut total = 0_u64;
    let mut fractional = false;
    let mut locations = Vec::new();
    let mut missing = 0;
    let profile = visit_cpu_profile(xml, Some(pid), |frames, raw, mut location| {
        if frames.is_empty() {
            missing += 1;
            return Ok(());
        }
        let mut key = String::new();
        for frame in frames.iter().rev() {
            if !key.is_empty() {
                key.push(';');
            }
            let demangled = crate::parsers::xctrace::demangle_symbol(frame);
            crate::folded::append_escaped_spans(&mut key, &demangled, ":");
        }
        let (weight, samples) = stacks.entry(key).or_default();
        *samples += 1;
        // Native weights are integral. Older exports can contain fractional
        // weights, which Inferno cannot represent. Count samples in that case.
        if let Some(value) = parse_integral_weight(raw) {
            total = total.checked_add(value).ok_or("xctrace weight overflow")?;
            *weight += value;
            location.weight = value;
        } else {
            fractional = true;
        }
        locations.push(location);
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
        locations,
        missing,
        folded,
        count_name,
    })
}

fn parse_integral_weight(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (mantissa, exp) = match raw.find(['e', 'E']) {
        Some(idx) => {
            let exp_str = &raw[idx + 1..];
            if exp_str.is_empty() {
                return None;
            }
            (&raw[..idx], Some(exp_str.parse::<i64>().ok()?))
        }
        None => (raw, None),
    };
    let (int_part, frac_part) = if let Some((int_part, frac_part)) = mantissa.split_once('.') {
        if int_part.is_empty() || frac_part.is_empty() {
            return None;
        }
        (int_part, frac_part)
    } else {
        if mantissa.is_empty() {
            return None;
        }
        (mantissa, "")
    };
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let Some(exp) = exp else {
        if !frac_part.bytes().all(|b| b == b'0') {
            return None;
        }
        return int_part.parse::<u64>().ok();
    };
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some(0);
    }
    let sig = trimmed.trim_end_matches('0');
    let trailing_zeros = trimmed.len() - sig.len();
    let frac_len = i128::try_from(frac_part.len()).ok()?;
    let shift = i128::from(exp)
        .checked_sub(frac_len)?
        .checked_add(i128::try_from(trailing_zeros).ok()?)?;
    // A non-zero significant digit shifted left by > 19 places always overflows u64.
    if !(0..=19).contains(&shift) {
        return None;
    }
    let mut value = sig.parse::<u64>().ok()?;
    for _ in 0..shift {
        value = value.checked_mul(10)?;
    }
    Some(value)
}

fn validate_controls(request: &ProfileRequest, limit_launch: bool) -> BackendResult<()> {
    crate::backends::capabilities::validate_request_controls(
        request,
        crate::backends::capabilities::macos_xctrace_capabilities(request.kind, limit_launch),
    )
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{fold_cpu, parse_integral_weight};

    #[test]
    fn parses_exact_integral_weights_without_lossy_float_rounding() {
        assert_eq!(parse_integral_weight("0"), Some(0));
        assert_eq!(parse_integral_weight("0.000"), Some(0));
        assert_eq!(parse_integral_weight("0e50"), Some(0));
        assert_eq!(parse_integral_weight("1000"), Some(1000));
        assert_eq!(parse_integral_weight("1000.0"), Some(1000));
        assert_eq!(parse_integral_weight("1000.000"), Some(1000));
        assert_eq!(parse_integral_weight("2500.000"), Some(2500));
        assert_eq!(parse_integral_weight("1e3"), Some(1000));
        assert_eq!(parse_integral_weight("1.5e3"), Some(1500));
        assert_eq!(parse_integral_weight("1.0e+3"), Some(1000));
        assert_eq!(parse_integral_weight("1000e-2"), Some(10));
        assert_eq!(
            parse_integral_weight("18446744073709551615"),
            Some(u64::MAX)
        );
        assert_eq!(
            parse_integral_weight("18446744073709551615.000"),
            Some(u64::MAX)
        );
        assert_eq!(
            parse_integral_weight("18446744073709551615e0"),
            Some(u64::MAX)
        );

        // Fractional, malformed, negative, or overflowing values must return None.
        for raw in [
            "1.5",
            "1.5e0",
            "1005e-2",
            "18446744073709551616",
            "18446744073709551616.0",
            "1e20",
            "1e9999999999999999999999999",
            "-1",
            "",
            ".",
            "1.",
            ".0",
            "1e",
            "1e+",
            "abc",
        ] {
            assert_eq!(parse_integral_weight(raw), None, "raw={raw:?}");
        }
    }

    #[test]
    fn fold_cpu_preserves_weights_for_decimal_and_scientific_integers() {
        let xml = r#"<table>
            <row><process pid="42"/><symbol>app::a</symbol><weight>1000.0</weight></row>
            <row><process pid="42"/><symbol>app::b</symbol><weight>2500.000</weight></row>
            <row><process pid="42"/><symbol>app::c</symbol><weight>1e3</weight></row>
            <row><process pid="42"/><symbol>app::d</symbol><weight>500</weight></row>
        </table>"#;
        let folded = fold_cpu(xml, 42).unwrap();
        assert_eq!(folded.count_name, "nanoseconds");
        assert_eq!(
            folded.folded,
            "app::a 1000\napp::b 2500\napp::c 1000\napp::d 500\n"
        );
    }

    #[test]
    fn fold_cpu_falls_back_to_sample_counts_for_mixed_fractional_or_overflowing_rows() {
        let mixed = r#"<table>
            <row><process pid="42"/><symbol>app::a</symbol><weight>1000.0</weight></row>
            <row><process pid="42"/><symbol>app::b</symbol><weight>1.5</weight></row>
        </table>"#;
        let folded = fold_cpu(mixed, 42).unwrap();
        assert_eq!(folded.count_name, "samples");
        assert_eq!(folded.folded, "app::a 1\napp::b 1\n");

        let overflow = r#"<table>
            <row><process pid="42"/><symbol>app::a</symbol><weight>1000</weight></row>
            <row><process pid="42"/><symbol>app::b</symbol><weight>1e20</weight></row>
        </table>"#;
        let folded = fold_cpu(overflow, 42).unwrap();
        assert_eq!(folded.count_name, "samples");
        assert_eq!(folded.folded, "app::a 1\napp::b 1\n");
    }
}
