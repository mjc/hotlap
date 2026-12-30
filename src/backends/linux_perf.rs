use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::{BackendResult, ProfileRequest, ProfileResult, ProfilerBackend};
use crate::cli::PerfEvent;
use crate::flamegraph::{
    BuiltinFlamegraphRenderer, FlamegraphRenderer, FlamegraphRequest, INFERNO_DEFAULT_TITLE,
};
use crate::manifest::{BackendName, RunManifest};
use crate::perfdata::fold::FoldOptions;
#[cfg(test)]
use crate::perfdata::fold::fold_perfdata_file_with_options_and_origin;
use crate::platform::{NativeThreadLister, ThreadLister};
use crate::process::{CommandOutput, CommandRunner, CommandSpec, FinalizationScope};
use crate::summary::threads::{
    FoldedStackSummary, render_folded_stack_summary_text, summarize_folded_stacks,
};
use crate::summary::{
    PerfProfileSummary, summarize_perfdata_profile_file_with_origin, write_perf_loss_counters,
};
use crate::symbols::{SymbolizerKind, perf_symbol_resolver_for_current_home_with_symbolizer};
use crate::tools::{HOTLAP_ADDR2LINE, PERF, ToolSpec, resolve_required_tools};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PerfRecordTarget {
    Command(Vec<String>),
    Process(u32),
    Threads(Vec<u32>),
}

const PERF_PROFILE_THREAD_LIMIT: usize = 20;
use crate::perfdata::fold::WorkerFoldRows as RayonWorkerRows;

#[derive(serde::Serialize)]
struct CpuProfileSummary<'a> {
    #[serde(flatten)]
    folded: &'a FoldedStackSummary,
    profile: &'a PerfProfileSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    rayon: Option<crate::summary::rayon::RayonProfileSummary>,
}

pub fn build_perf_record_command(
    event: PerfEvent,
    frequency: u32,
    callgraph: &str,
    output: &Path,
    target: PerfRecordTarget,
    duration_secs: u32,
) -> CommandSpec {
    let mut command = CommandSpec::new("perf")
        .recording()
        .arg("record".to_string());
    if event != PerfEvent::Default {
        command = command.args(["-e".to_string(), event.to_string()]);
    }
    command = command.args([
        "-F".to_string(),
        frequency.to_string(),
        "--sample-cpu".to_string(),
        "-g".to_string(),
        "--call-graph".to_string(),
        callgraph.to_string(),
    ]);

    command = match &target {
        PerfRecordTarget::Command(_) => command,
        PerfRecordTarget::Process(pid) => command.args(["-p".to_string(), pid.to_string()]),
        PerfRecordTarget::Threads(tids) => command.args([
            "-t".to_string(),
            tids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(","),
        ]),
    };

    command = command.args([
        "-o".to_string(),
        output.display().to_string(),
        "--".to_string(),
    ]);

    match target {
        PerfRecordTarget::Command(profiled_command) => command.args(profiled_command).interactive(),
        PerfRecordTarget::Process(_) | PerfRecordTarget::Threads(_) => {
            command.args(["sleep".to_string(), duration_secs.to_string()])
        }
    }
}

pub struct LinuxPerfBackend<'a, R, T = NativeThreadLister, F = BuiltinFlamegraphRenderer> {
    runner: &'a R,
    thread_lister: T,
    flamegraph_renderer: F,
}

impl<'a, R> LinuxPerfBackend<'a, R, NativeThreadLister, BuiltinFlamegraphRenderer> {
    pub fn new(runner: &'a R) -> Self {
        Self {
            runner,
            thread_lister: NativeThreadLister::default(),
            flamegraph_renderer: BuiltinFlamegraphRenderer,
        }
    }

    pub fn with_renderer<F>(
        runner: &'a R,
        flamegraph_renderer: F,
    ) -> LinuxPerfBackend<'a, R, NativeThreadLister, F> {
        LinuxPerfBackend {
            runner,
            thread_lister: NativeThreadLister::default(),
            flamegraph_renderer,
        }
    }
}

impl<'a, R, T> LinuxPerfBackend<'a, R, T, BuiltinFlamegraphRenderer> {
    pub fn with_thread_lister(runner: &'a R, thread_lister: T) -> Self {
        Self {
            runner,
            thread_lister,
            flamegraph_renderer: BuiltinFlamegraphRenderer,
        }
    }
}

impl<R, T, F> ProfilerBackend for LinuxPerfBackend<'_, R, T, F>
where
    R: CommandRunner,
    T: ThreadLister,
    F: FlamegraphRenderer,
{
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        crate::backends::capabilities::validate_request_controls(
            request,
            crate::backends::capabilities::LINUX_PERF_CAPABILITIES,
        )?;
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        let target = self.perf_record_target(request)?;
        let tool_versions = resolve_required_tools(
            self.runner,
            &linux_perf_tools(
                request.symbols,
                request.symbolizer,
                &self.flamegraph_renderer,
            ),
        )?;
        layout.prepare()?;

        let perf_data = layout.raw_profile("perf.data");
        let (command, jpperf) = build_capture_command(request, &perf_data, target.clone());
        let capture_started = capture_start_time();
        let output = self.runner.run(&command)?;
        let recorder_failed = !output.succeeded_or_interrupted();
        if recorder_failed && !is_non_empty_file(&perf_data) {
            return Err(record_perf_failure(&output, &layout));
        }
        let _finalization = FinalizationScope::enter();
        let jit = jpperf.map_or_else(CapturedJitArtifacts::default, |launch| {
            launch.capture(&perf_data, capture_started)
        });
        let (folded_stacks, profile_summary, worker_rows) = fold_with_logs(
            &perf_data,
            request,
            self.runner,
            &layout,
            &output,
            recorder_failed,
        )?;
        let folded_summary = summarize_folded_stacks(&folded_stacks);
        std::fs::write(layout.stacks_folded(), &folded_stacks)?;
        write_profile_summary(
            &layout,
            &profile_summary,
            &folded_summary,
            &folded_stacks,
            request.event,
            worker_rows,
        )?;
        let flamegraph_output = match self.flamegraph_renderer.render(&FlamegraphRequest {
            title: INFERNO_DEFAULT_TITLE.to_string(),
            folded_stacks,
            output: layout.flamegraph_svg(),
        }) {
            Ok(output) => output,
            Err(error) => {
                crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"))?;
                return Err(error);
            }
        };

        crate::beam::detect::write_log(layout.stdout_log(), &output.stdout)?;
        let mut stderr = output.stderr;
        stderr.extend(flamegraph_output.stderr);
        crate::beam::detect::write_log(layout.stderr_log(), &stderr)?;
        std::fs::write(layout.command_txt(), command_text(request, &target))?;
        write_tool_errors(&layout, output.status_code, &stderr, recorder_failed)?;

        let mut manifest = build_perf_manifest(
            request,
            &layout,
            perf_data,
            started_at_unix_ms,
            output.status_code,
            tool_versions,
            recorder_failed,
        )?;
        manifest.artifacts.extend(jit.paths);
        manifest.diagnostics.extend(jit.diagnostics);
        if !profile_summary.beam_pids.is_empty() {
            manifest.diagnostics.push(format!(
                "BEAM image mapped in perf for PIDs {:?}. Native CPU sample weights retained.",
                profile_summary.beam_pids
            ));
        }
        let completion = super::ProfileCompletion::from_recorder(
            output.status_code,
            self.runner.cancellation_signal(),
        );
        write_perf_manifest_and_capture(
            &layout,
            &mut manifest,
            &profile_summary,
            request.pid.or(request.threads_of_pid),
            completion,
            recorder_failed,
        )?;

        Ok(ProfileResult {
            layout,
            manifest,
            completion,
        })
    }
}

fn build_capture_command(
    request: &ProfileRequest,
    perf_data: &Path,
    target: PerfRecordTarget,
) -> (CommandSpec, Option<JpPerfLaunch>) {
    let jpperf = match &target {
        PerfRecordTarget::Command(argv) => Some(JpPerfLaunch::new(argv)),
        PerfRecordTarget::Process(_) | PerfRecordTarget::Threads(_) => None,
    };
    let mut command = build_perf_record_command(
        request.event,
        request.frequency,
        &request.call_graph.to_string(),
        perf_data,
        target,
        request.duration_secs,
    )
    .capture_output();
    if jpperf.as_ref().is_some_and(JpPerfLaunch::authorized) {
        // jitdump timestamps use CLOCK_MONOTONIC.
        command
            .args
            .splice(1..1, ["--clockid".into(), "mono".into()]);
    }
    (command, jpperf)
}

struct JpPerfLaunch {
    gate: crate::beam::jit::JpPerfGateReport,
    directory: Option<PathBuf>,
}

const BEAM_ENV_VARS: &[&str] = &[
    "ERL_FLAGS",
    "ERL_AFLAGS",
    "ERL_ZFLAGS",
    "ELIXIR_ERL_OPTIONS",
];

fn is_beam_env_var(name: &str) -> bool {
    BEAM_ENV_VARS.contains(&name)
}

fn is_env_wrapper(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        == Some("env")
}

fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn unwrap_env_command<'a>(
    command: &'a [String],
    inherited: &[(&str, String)],
) -> (&'a [String], Vec<(String, String)>) {
    let mut env_map = std::collections::BTreeMap::new();
    for (name, value) in inherited {
        if is_beam_env_var(name) {
            env_map.insert((*name).to_owned(), value.clone());
        }
    }
    let mut rest = command;
    while let Some(program) = rest.first() {
        if !is_env_wrapper(program) {
            break;
        }
        let mut idx = 1_usize;
        while let Some(tok) = rest.get(idx) {
            if tok == "--" {
                idx += 1;
                break;
            }
            if tok == "-i" || tok == "--ignore-environment" {
                env_map.clear();
                idx += 1;
            } else if tok == "-u" || tok == "--unset" {
                let Some(name) = rest.get(idx + 1) else {
                    return (
                        command,
                        inherited
                            .iter()
                            .map(|(k, v)| ((*k).to_owned(), v.clone()))
                            .collect(),
                    );
                };
                env_map.remove(name.as_str());
                idx += 2;
            } else if let Some(name) = tok.strip_prefix("--unset=") {
                env_map.remove(name);
                idx += 1;
            } else if tok.starts_with('-') && tok.len() > 1 {
                // Unknown env flag (such as -S or -C); avoid guessing operand boundaries.
                return (
                    command,
                    inherited
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), v.clone()))
                        .collect(),
                );
            } else {
                break;
            }
        }
        while let Some(tok) = rest.get(idx) {
            let Some((name, value)) = tok.split_once('=') else {
                break;
            };
            if !is_valid_env_name(name) {
                break;
            }
            if is_beam_env_var(name) {
                env_map.insert(name.to_owned(), value.to_owned());
            }
            idx += 1;
        }
        rest = &rest[idx..];
    }
    (rest, env_map.into_iter().collect())
}

impl JpPerfLaunch {
    fn new(command: &[String]) -> Self {
        let inherited: Vec<(&str, String)> = BEAM_ENV_VARS
            .iter()
            .filter_map(|name| std::env::var(name).ok().map(|value| (*name, value)))
            .collect();
        let (effective_argv, env_owned) = unwrap_env_command(command, &inherited);
        let env: Vec<_> = env_owned
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        Self {
            gate: crate::beam::jit::evaluate_jpperf_gate(effective_argv, &env),
            directory: crate::beam::jit::jpperf_directory(effective_argv, &env),
        }
    }

    fn authorized(&self) -> bool {
        self.gate.mode == crate::beam::jit::JpPerfMode::EnabledWithWxRisk
    }

    fn capture(self, perf_data: &Path, started: SystemTime) -> CapturedJitArtifacts {
        let mut captured = if self.authorized() {
            collect_beam_jit_artifacts(perf_data, started, self.directory.as_deref())
        } else {
            CapturedJitArtifacts::default()
        };
        captured.diagnostics.extend(self.gate.warnings);
        captured
    }
}

#[derive(Default)]
struct CapturedJitArtifacts {
    paths: Vec<PathBuf>,
    diagnostics: Vec<String>,
}

fn collect_beam_jit_artifacts(
    perf_data: &Path,
    started: SystemTime,
    directory: Option<&Path>,
) -> CapturedJitArtifacts {
    let mut captured = CapturedJitArtifacts::default();
    let Ok(candidates) = crate::perfdata::fold::beam_jit_capture_candidates(perf_data) else {
        captured
            .diagnostics
            .push("Could not verify BEAM JIT artifact ownership from perf metadata.".into());
        return captured;
    };
    for (pid, marker) in candidates {
        let map_name = format!("perf-{pid}.map");
        let dump_name = format!("jit-{pid}.dump");
        let dump = marker.filter(|path| path.is_absolute());
        let map = dump
            .as_deref()
            .and_then(Path::parent)
            .or(directory)
            .map(|directory| directory.join(&map_name));
        let artifacts = [
            (
                map.as_deref(),
                &map_name,
                crate::beam::jit::MAX_PERF_MAP_BYTES,
            ),
            (
                dump.as_deref(),
                &dump_name,
                crate::perfdata::jit::MAX_JITDUMP_BYTES,
            ),
        ];
        for (source, name, max_bytes) in artifacts {
            let Some(source) = source else {
                continue;
            };
            let destination = crate::perfdata::fold::jit::sidecar_path(perf_data, name);
            match copy_fresh_jit_artifact(source, &destination, started, max_bytes, pid) {
                Ok(true) => captured.paths.push(destination),
                Ok(false) => {}
                Err(_) => captured
                    .diagnostics
                    .push(format!("Could not preserve BEAM JIT artifact {name}.")),
            }
        }
    }
    captured
}

fn copy_fresh_jit_artifact(
    source: &Path,
    destination: &Path,
    started: SystemTime,
    max_bytes: u64,
    pid: u32,
) -> std::io::Result<bool> {
    use std::io::{Read as _, Seek as _};

    let Some(mut file) = crate::perfdata::fold::jit::open_regular(source, max_bytes) else {
        return Ok(false);
    };
    let metadata = file.metadata()?;
    if metadata.modified()? < started || metadata.created().is_ok_and(|created| created < started) {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let uid = rustix::process::geteuid().as_raw();
        if metadata.uid() != uid || metadata.nlink() != 1 {
            return Ok(false);
        }
    }
    if source.extension().is_some_and(|ext| ext == "dump") {
        let header = crate::perfdata::jit::JitDumpHeader::read(&mut file);
        if !header.is_ok_and(|header| header.pid == pid && header.flags == 0) {
            return Ok(false);
        }
        file.rewind()?;
    }
    let mut temp = tempfile::NamedTempFile::new_in(destination.parent().unwrap_or(Path::new(".")))?;
    let copied = std::io::copy(&mut file.by_ref().take(max_bytes + 1), &mut temp)?;
    let after = file.metadata()?;
    if copied != metadata.len()
        || after.modified()? != metadata.modified()?
        || after.len() != metadata.len()
    {
        return Ok(false);
    }
    temp.persist_noclobber(destination)?;
    Ok(true)
}

fn build_perf_manifest(
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    perf_data: std::path::PathBuf,
    started_at_unix_ms: u128,
    exit_status: Option<i32>,
    tool_versions: Vec<crate::tools::ToolVersion>,
    recorder_failed: bool,
) -> BackendResult<RunManifest> {
    Ok(RunManifest {
        name: request.name.clone(),
        command: request.command.clone(),
        cwd: std::env::current_dir()?,
        profile_kind: request.kind,
        requested_backend: BackendName::LinuxPerf,
        actual_backend: BackendName::LinuxPerf,
        fallback_reason: None,
        platform: std::env::consts::OS.to_string(),
        started_at_unix_ms,
        ended_at_unix_ms: Some(unix_ms_now()),
        exit_status,
        requested_controls: request.requested_controls(),
        measurement: Some(crate::manifest::NativeMeasurement::Perf {
            frequency: request.frequency,
            event: request.event,
            call_graph: request.call_graph,
        }),
        record_target: record_target_label(request).to_string(),
        duration_secs: attach_duration(request),
        tool_versions,
        artifacts: perf_artifacts(layout, perf_data),
        diagnostics: perf_diagnostics(exit_status, recorder_failed),
    })
}

fn perf_artifacts(
    layout: &ArtifactLayout,
    perf_data: std::path::PathBuf,
) -> Vec<std::path::PathBuf> {
    let mut artifacts = layout.standard_manifest_artifacts();
    let worker_path = layout
        .root()
        .join(crate::summary::rayon_views::STACKS_RAYON_WORKERS_FOLDED);
    if worker_path.is_file() {
        artifacts.push(worker_path);
    }
    artifacts.push(perf_data);
    artifacts.push(layout.stacks_folded());
    artifacts.push(layout.flamegraph_svg());
    artifacts
}

fn write_perf_manifest_and_capture(
    layout: &ArtifactLayout,
    manifest: &mut RunManifest,
    profile_summary: &PerfProfileSummary,
    target_pid: Option<u32>,
    completion: super::ProfileCompletion,
    recorder_failed: bool,
) -> BackendResult<()> {
    crate::capture::CaptureRecord::from_linux_perf(
        manifest,
        profile_summary,
        target_pid,
        completion,
        recorder_failed,
    )
    .publish_manifest_and_capture(layout, manifest)?;
    Ok(())
}

fn fold_with_logs<R: CommandRunner>(
    perf_data: &Path,
    request: &ProfileRequest,
    runner: &R,
    layout: &ArtifactLayout,
    output: &CommandOutput,
    recorder_failed: bool,
) -> BackendResult<(String, PerfProfileSummary, Option<RayonWorkerRows>)> {
    match fold_and_summarize_perfdata(
        perf_data,
        request.symbols,
        request.symbolizer,
        runner,
        1_000_000_000,
        PERF_PROFILE_THREAD_LIMIT,
    ) {
        Ok(result) => Ok(result),
        Err(error) => {
            crate::beam::detect::write_log(layout.stdout_log(), &output.stdout)?;
            crate::beam::detect::write_log(layout.stderr_log(), &output.stderr)?;
            let message = if recorder_failed {
                format!(
                    "perf record exited with {:?}: {}; failed to fold perf.data: {error}\n",
                    output.status_code,
                    String::from_utf8_lossy(&output.stderr).trim_end_matches('\n')
                )
            } else {
                format!("{error}\n")
            };
            crate::beam::detect::write_log(layout.tool_errors_log(), message)?;
            Err(error)
        }
    }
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
                "perf record exited with {status_code:?}: {}\n",
                String::from_utf8_lossy(stderr).trim_end_matches('\n')
            ),
        )
    } else if !stderr.is_empty() {
        crate::beam::detect::write_log(layout.tool_errors_log(), stderr)
    } else {
        crate::beam::detect::write_log(layout.tool_errors_log(), "")
    }
}

fn perf_diagnostics(status_code: Option<i32>, recorder_failed: bool) -> Vec<String> {
    let mut diagnostics = vec!["perf record executed".to_string()];
    if recorder_failed {
        diagnostics.push(format!(
            "perf record exited with {status_code:?}; perf.data artifacts were preserved"
        ));
    }
    diagnostics
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn record_perf_failure(
    output: &CommandOutput,
    layout: &ArtifactLayout,
) -> Box<dyn std::error::Error + Send + Sync> {
    let _ = crate::beam::detect::write_log(layout.stdout_log(), &output.stdout);
    let _ = crate::beam::detect::write_log(layout.stderr_log(), &output.stderr);
    let error = format!(
        "perf record exited with {:?}: {}",
        output.status_code,
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = crate::beam::detect::write_log(layout.tool_errors_log(), format!("{error}\n"));
    error.into()
}

fn write_profile_summary(
    layout: &ArtifactLayout,
    profile: &PerfProfileSummary,
    folded: &FoldedStackSummary,
    stacks: &str,
    event: PerfEvent,
    worker_rows: Option<RayonWorkerRows>,
) -> BackendResult<()> {
    use std::fmt::Write as _;

    let rayon = if let Some(rows) = worker_rows {
        let mut summary =
            crate::summary::rayon::summarize_folded_rayon_with_worker_rows(stacks, &rows.stacks);
        if let Some(report) = summary.as_mut() {
            let hardware = rows
                .placement
                .finish(crate::summary::rayon_hardware::CpuPlacementSource::LinuxPerf);
            let mut hardware = hardware;
            if hardware.sampled_workers > 0 {
                if let Ok(topology) = crate::summary::rayon_hardware::read_linux_numa_topology(
                    Path::new("/sys/devices/system/node"),
                ) {
                    let locality = crate::summary::rayon_hardware::map_numa_locality(
                        &hardware,
                        &topology,
                        "/sys/devices/system/node",
                        topology.len() == 1,
                    );
                    hardware.numa_locality = Some(locality);
                    hardware.unavailable.retain(|entry| {
                        entry.metric != crate::summary::rayon_hardware::HardwareMetric::NumaLocality
                    });
                    hardware.unavailable.push(crate::summary::rayon_hardware::UnavailableHardwareMetric { metric: crate::summary::rayon_hardware::HardwareMetric::NumaLocality, reason: "CPU execution-node residency observed; local versus remote memory access counters were not collected".into() });
                }
                report.hardware = Some(hardware);
            }
            let workers = render_rayon_worker_folded(&rows.stacks)?;
            if !workers.is_empty() {
                std::fs::write(
                    layout
                        .root()
                        .join(crate::summary::rayon_views::STACKS_RAYON_WORKERS_FOLDED),
                    workers,
                )?;
            }
        }
        summary
    } else {
        crate::summary::rayon::summarize_folded_rayon_without_worker_balance(stacks)
    };
    let rayon_unit = match event {
        PerfEvent::Cycles => "cycles",
        PerfEvent::CpuClock | PerfEvent::TaskClock => "nanoseconds",
        PerfEvent::Default => "units",
    };
    let summary = CpuProfileSummary {
        folded,
        profile,
        rayon,
    };
    let mut text = render_folded_stack_summary_text(folded);
    write_perf_loss_counters(
        &mut text,
        profile.lost_records,
        profile.lost_samples,
        profile.dropped_samples,
    )?;
    if let Some(span) = summary.profile.timeline.duration_ns {
        writeln!(text, "recorded sample span: {span} ns")?;
    } else {
        text.push_str("recorded sample span: unavailable\n");
    }
    for thread in &summary.profile.threads {
        writeln!(
            text,
            "thread {} ({}): {} samples, {} weighted samples",
            thread.tid, thread.comm, thread.samples, thread.weighted_samples
        )?;
    }
    if let Some(rayon) = &summary.rayon {
        text.push('\n');
        text.push_str(&crate::summary::rayon::render_rayon_summary_text(
            rayon, rayon_unit,
        ));
    }
    std::fs::write(layout.summary_txt(), text)?;
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&summary)?),
    )?;
    Ok(())
}

fn render_rayon_worker_folded(
    rows: &crate::summary::rayon::FoldedWorkerRows,
) -> BackendResult<String> {
    use std::fmt::Write as _;

    let mut folded = String::new();
    for (&(pid, tid), stacks) in rows {
        let frame =
            crate::summary::rayon_views::format_worker_frame(&format!("pid:{pid}/tid:{tid}"))?;
        for (stack, &(_, weight)) in stacks {
            if weight == 0
                || stack.is_empty()
                || !crate::summary::rayon::is_worker_stack(&stack.split(';').collect::<Vec<_>>())
            {
                continue;
            }
            writeln!(folded, "{frame};{stack} {weight}")?;
        }
    }
    Ok(folded)
}

fn fold_and_summarize_perfdata<R: CommandRunner>(
    perf_data: &Path,
    symbols: bool,
    symbolizer: SymbolizerKind,
    runner: &R,
    bucket_width_ns: u64,
    limit: usize,
) -> BackendResult<(String, PerfProfileSummary, Option<RayonWorkerRows>)> {
    let options = FoldOptions {
        count_periods: true,
        inline: true,
    };
    let output = if symbols {
        let resolver =
            perf_symbol_resolver_for_current_home_with_symbolizer(runner, perf_data, symbolizer);
        crate::perfdata::fold::fold_perfdata_file_with_worker_rows_and_symbols(
            perf_data, options, &resolver,
        )?
    } else {
        crate::perfdata::fold::fold_perfdata_file_with_worker_rows(perf_data, options)?
    };
    let summary = summarize_perfdata_profile_file_with_origin(
        perf_data,
        bucket_width_ns,
        limit,
        output.first_sample_time,
    )?;
    Ok((output.folded, summary, output.workers))
}

impl<R, T, F> LinuxPerfBackend<'_, R, T, F>
where
    T: ThreadLister,
{
    fn perf_record_target(&self, request: &ProfileRequest) -> BackendResult<PerfRecordTarget> {
        if let Some(pid) = request.pid {
            Ok(PerfRecordTarget::Process(pid))
        } else if let Some(pid) = request.threads_of_pid {
            Ok(PerfRecordTarget::Threads(
                self.thread_lister.thread_ids(pid)?,
            ))
        } else if request.tids.is_empty() {
            Ok(PerfRecordTarget::Command(request.command.clone()))
        } else {
            Ok(PerfRecordTarget::Threads(request.tids.clone()))
        }
    }
}

fn record_target_label(request: &ProfileRequest) -> &'static str {
    if request.pid.is_some() {
        "process"
    } else if request.threads_of_pid.is_some() {
        "threads_of_pid"
    } else if request.tids.is_empty() {
        "command"
    } else {
        "threads"
    }
}

fn attach_duration(request: &ProfileRequest) -> Option<u32> {
    if request.pid.is_some() || request.threads_of_pid.is_some() || !request.tids.is_empty() {
        Some(request.duration_secs)
    } else {
        None
    }
}

fn command_text(request: &ProfileRequest, target: &PerfRecordTarget) -> String {
    if let Some(pid) = request.pid {
        format!("pid:{pid}\n")
    } else if let Some(pid) = request.threads_of_pid {
        format!(
            "threads-of-pid:{pid} tids:{}\n",
            target
                .thread_ids()
                .map(|tid| tid.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )
    } else if request.tids.is_empty() {
        format!(
            "{}\n",
            crate::beam::detect::safe_command_line(&request.command)
        )
    } else {
        format!(
            "tids:{}\n",
            request
                .tids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

impl PerfRecordTarget {
    fn thread_ids(&self) -> impl Iterator<Item = u32> + '_ {
        match self {
            Self::Threads(tids) => tids.iter().copied(),
            Self::Command(_) | Self::Process(_) => [].iter().copied(),
        }
    }
}

fn linux_perf_tools(
    symbols: bool,
    symbolizer: SymbolizerKind,
    renderer: &impl FlamegraphRenderer,
) -> Vec<ToolSpec> {
    let mut tools = linux_perf_fold_tools(symbols, symbolizer);
    tools.extend(renderer.tool_specs());
    tools
}

pub(crate) fn linux_perf_fold_tools(symbols: bool, symbolizer: SymbolizerKind) -> Vec<ToolSpec> {
    let mut tools = vec![PERF];
    if symbols && symbolizer == SymbolizerKind::Addr2line {
        tools.push(HOTLAP_ADDR2LINE);
    }
    tools
}

fn capture_start_time() -> SystemTime {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `clock_gettime(CLOCK_REALTIME_COARSE, &mut ts)` writes a valid
        // timespec matching the coarse kernel clock used by Linux VFS file
        // timestamps (always `<=` fine-grained `CLOCK_REALTIME`).
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &raw mut ts) };
        if rc == 0
            && let (Ok(secs), Ok(nanos)) = (u64::try_from(ts.tv_sec), u32::try_from(ts.tv_nsec))
        {
            return UNIX_EPOCH + std::time::Duration::new(secs, nanos);
        }
    }
    SystemTime::now()
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perfdata::count_file_record_at_calls;
    use crate::perfdata::fold::fold_perfdata_file_with_options;
    use crate::process::CommandOutput;
    use crate::summary::summarize_perfdata_profile_file;

    struct TestRunner;

    impl CommandRunner for TestRunner {
        fn run(&self, _: &CommandSpec) -> std::io::Result<CommandOutput> {
            Ok(CommandOutput {
                status_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    struct FixtureRunner(Vec<u8>);

    impl CommandRunner for FixtureRunner {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            if let Some([_, output]) = command.args.windows(2).find(|args| args[0] == "-o") {
                std::fs::write(output, &self.0)?;
            }
            TestRunner.run(command)
        }
    }

    #[test]
    fn public_backend_profile_preserves_outputs_and_traversal_counts() {
        use crate::cli::{PerfCallGraph, ProfileKind};

        for (bytes, records, fold_passes, first_sample_ns) in [
            (mixed_sample_perfdata(), 4, 1, 32),
            (dynamic_stream_fallback_perfdata(), 3, 2, 9),
        ] {
            let input = tempfile::NamedTempFile::new().expect("fixture file");
            std::fs::write(input.path(), &bytes).expect("write fixture");
            let expected_folded = fold_perfdata_file_with_options(
                input.path(),
                FoldOptions {
                    count_periods: true,
                    inline: true,
                },
            )
            .expect("standalone fold");
            let (expected_profile, standalone_visits) = count_file_record_at_calls(|| {
                summarize_perfdata_profile_file(input.path(), 1_000_000_000, 20)
                    .expect("standalone two-pass summary")
            });
            let out = tempfile::tempdir().expect("artifact directory");
            let request = ProfileRequest {
                kind: ProfileKind::Cpu,
                command: vec!["true".into()],
                out_dir: out.path().join("cpu"),
                name: None,
                json: false,
                symbols: false,
                symbolizer: SymbolizerKind::Addr2line,
                frequency: 99,
                event: PerfEvent::CpuClock,
                call_graph: PerfCallGraph::Fp,
                pid: None,
                tids: Vec::new(),
                threads_of_pid: None,
                duration_secs: crate::cli::DEFAULT_PROFILE_DURATION_SECS,
                offcpu_method: None,
                async_backend: None,
                tokio_console_addr: None,
            };
            let runner = FixtureRunner(bytes);
            let backend = LinuxPerfBackend::new(&runner);
            let (result, visits) = count_file_record_at_calls(|| {
                backend.profile(&request).expect("public backend profile")
            });
            let folded =
                std::fs::read_to_string(result.layout.stacks_folded()).expect("read folded output");
            let summary: serde_json::Value = serde_json::from_slice(
                &std::fs::read(result.layout.summary_json()).expect("read summary JSON"),
            )
            .expect("parse summary JSON");

            assert_eq!(folded, expected_folded);
            assert_eq!(
                summary["profile"],
                serde_json::to_value(&expected_profile).unwrap()
            );
            assert_eq!(
                expected_profile.timeline.first_sample_ns,
                Some(first_sample_ns)
            );
            assert_eq!(standalone_visits, 2 * records);
            assert_eq!(visits, (fold_passes + 1) * records);
        }
    }

    #[test]
    fn public_backend_artifacts_report_loss_channels_and_summarize_replays_them() {
        use crate::cli::{PerfCallGraph, ProfileKind};
        use crate::perfdata::records::{
            PERF_RECORD_LOST, PERF_RECORD_LOST_SAMPLES, PERF_RECORD_MISC_LOST_SAMPLES_BPF,
        };

        // Linux perf v7.2.9 tools/perf/util/session.c:2050-2059 reports separate
        // counters. Linux v7.1 tools/lib/perf/include/perf/event.h:73 marks BPF drops.
        for (lost_records, lost_samples, dropped_samples) in [(9_u64, 7_u64, 11_u64), (0, 0, 0)] {
            let mut bytes = tiny_timed_perfdata();
            if lost_records != 0 {
                bytes.extend(record(
                    PERF_RECORD_LOST,
                    &[1_u64.to_le_bytes(), lost_records.to_le_bytes()].concat(),
                ));
                bytes.extend(record(
                    PERF_RECORD_LOST_SAMPLES,
                    &lost_samples.to_le_bytes(),
                ));
                bytes.extend(record_with_misc(
                    PERF_RECORD_LOST_SAMPLES,
                    PERF_RECORD_MISC_LOST_SAMPLES_BPF,
                    &dropped_samples.to_le_bytes(),
                ));
                let data_size = bytes.len() as u64 - 248;
                bytes[48..56].copy_from_slice(&data_size.to_le_bytes());
            }
            let out = tempfile::tempdir().expect("artifact directory");
            let request = ProfileRequest {
                kind: ProfileKind::Cpu,
                command: vec!["true".into()],
                out_dir: out.path().join("cpu"),
                name: None,
                json: false,
                symbols: false,
                symbolizer: SymbolizerKind::Addr2line,
                frequency: 99,
                event: PerfEvent::CpuClock,
                call_graph: PerfCallGraph::Fp,
                pid: None,
                tids: Vec::new(),
                threads_of_pid: None,
                duration_secs: crate::cli::DEFAULT_PROFILE_DURATION_SECS,
                offcpu_method: None,
                async_backend: None,
                tokio_console_addr: None,
            };
            let runner = FixtureRunner(bytes);
            let result = LinuxPerfBackend::new(&runner)
                .profile(&request)
                .expect("public backend profile");
            let json_text =
                std::fs::read_to_string(result.layout.summary_json()).expect("read summary JSON");
            let json: serde_json::Value = serde_json::from_str(&json_text).expect("summary JSON");
            assert_eq!(json["profile"]["lost_records"], lost_records);
            assert_eq!(json["profile"]["lost_samples"], lost_samples);
            assert_eq!(json["profile"]["dropped_samples"], dropped_samples);

            let text =
                std::fs::read_to_string(result.layout.summary_txt()).expect("read summary text");
            for expected in [
                format!("PERF_RECORD_LOST reported losses (sum of payload values): {lost_records}"),
                format!("non-BPF LOST_SAMPLES counter: {lost_samples}"),
                format!("BPF LOST_SAMPLES dropped-sample counter: {dropped_samples}"),
                "loss counters may overlap; they are not unique physical-loss totals".into(),
            ] {
                assert!(
                    text.lines().any(|line| line == expected),
                    "missing {expected:?} in {text:?}"
                );
            }
            assert!(!text.contains("lossless"));
            assert!(!text.contains("no losses"));

            let artifact_dir = request.out_dir.to_str().expect("artifact path");
            let replay = crate::run_cli(["hotlap", "plumbing", "summarize", artifact_dir])
                .expect("summarize artifact text");
            assert_eq!(replay.stdout, text);
            let replay =
                crate::run_cli(["hotlap", "plumbing", "summarize", "--json", artifact_dir])
                    .expect("summarize artifact JSON");
            assert_eq!(replay.stdout, json_text);
        }
    }

    #[test]
    fn profile_serialization_wrapper_reuses_owned_profile_storage() {
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        std::fs::write(file.path(), mixed_sample_perfdata()).expect("write fixture");
        let mut profile = summarize_perfdata_profile_file(file.path(), 3, 20)
            .expect("standalone profile summary");
        profile.threads[0].cpus = vec![0, 2];
        let folded = summarize_folded_stacks("sample;frame 11\n");
        assert_ne!(
            profile.threads,
            [] as [crate::summary::threads::ThreadProfileSummary; 0]
        );
        assert_ne!(profile.threads[0].comm, "");
        assert_ne!(profile.threads[0].cpus, [] as [u32; 0]);
        assert_ne!(
            profile.timeline.buckets,
            [] as [crate::summary::timeline::TimelineBucket; 0]
        );

        let summary = CpuProfileSummary {
            folded: &folded,
            profile: &profile,
            rayon: None,
        };
        let mut expected = serde_json::to_value(&folded).expect("folded JSON");
        expected.as_object_mut().unwrap().insert(
            "profile".into(),
            serde_json::to_value(&profile).expect("profile JSON"),
        );
        assert_eq!(serde_json::to_value(&summary).unwrap(), expected);
        let out = tempfile::tempdir().expect("artifact directory");
        let layout = ArtifactLayout::new(out.path().to_path_buf());
        write_profile_summary(&layout, &profile, &folded, "", PerfEvent::Default, None)
            .expect("write profile summary");
        let actual: serde_json::Value = serde_json::from_slice(
            &std::fs::read(layout.summary_json()).expect("read summary JSON"),
        )
        .expect("parse summary JSON");
        assert_eq!(actual, expected);

        assert!(
            std::ptr::eq(summary.profile.threads.as_ptr(), profile.threads.as_ptr()),
            "serialization wrapper must reuse the thread allocation"
        );
        assert!(std::ptr::eq(
            summary.profile.threads[0].comm.as_ptr(),
            profile.threads[0].comm.as_ptr()
        ));
        assert!(std::ptr::eq(
            summary.profile.threads[0].cpus.as_ptr(),
            profile.threads[0].cpus.as_ptr()
        ));
        assert!(std::ptr::eq(
            summary.profile.timeline.buckets.as_ptr(),
            profile.timeline.buckets.as_ptr()
        ));
    }

    #[test]
    fn worker_folded_artifact_uses_escaped_pid_tid_root_and_period_weight() {
        let rows = std::collections::BTreeMap::from([(
            (7, 20),
            std::collections::BTreeMap::from([
                ("app::startup".to_owned(), (4, 50)),
                (
                    "rayon_core::registry::main_loop;app::work".to_owned(),
                    (3, 99),
                ),
            ]),
        )]);
        let actual = render_rayon_worker_folded(&rows).expect("render worker folded rows");
        assert_eq!(
            actual,
            "[worker] pid:7/tid:20;rayon_core::registry::main_loop;app::work 99\n"
        );
    }

    #[test]
    fn combined_backend_summary_reuses_the_fold_record_traversal() {
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        let fixture = tiny_timed_perfdata();
        std::fs::write(file.path(), &fixture).expect("write fixture");
        if let Some(path) = std::env::var_os("HOTLAP_RED_FIXTURE") {
            std::fs::write(path, &fixture).expect("save RED fixture");
        }

        let runner = TestRunner;
        let expected_folded = fold_perfdata_file_with_options(
            file.path(),
            FoldOptions {
                count_periods: true,
                inline: true,
            },
        )
        .expect("legacy fold");
        let expected_profile = summarize_perfdata_profile_file(file.path(), 1_000_000_000, 20)
            .expect("legacy two-pass summary");

        let (actual, record_traversals) = count_file_record_at_calls(|| {
            fold_and_summarize_perfdata(
                file.path(),
                false,
                SymbolizerKind::Addr2line,
                &runner,
                1_000_000_000,
                20,
            )
            .expect("combined backend output")
        });

        assert_eq!(actual.0, expected_folded);
        assert_eq!(actual.1, expected_profile);
        assert_eq!(record_traversals, 2, "one fold plus one summary traversal");
    }

    #[test]
    fn combined_backend_traverses_each_mixed_sample_record_twice() {
        let bytes = mixed_sample_perfdata();
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        std::fs::write(file.path(), &bytes).expect("write fixture");
        let runner = TestRunner;

        let expected_folded = fold_perfdata_file_with_options(
            file.path(),
            FoldOptions {
                count_periods: true,
                inline: true,
            },
        )
        .expect("legacy fold");
        let expected_profile =
            summarize_perfdata_profile_file(file.path(), 3, 20).expect("legacy two-pass summary");
        let (actual, record_traversals) = count_file_record_at_calls(|| {
            fold_and_summarize_perfdata(
                file.path(),
                false,
                SymbolizerKind::Addr2line,
                &runner,
                3,
                20,
            )
            .expect("combined backend output")
        });

        assert_eq!(actual.0, expected_folded);
        assert_eq!(actual.1, expected_profile);
        assert_eq!(actual.1.timeline.first_sample_ns, Some(32));
        assert_eq!(actual.1.timeline.bucket_width_ns, 3);
        assert_eq!(
            actual
                .1
                .timeline
                .buckets
                .iter()
                .map(|bucket| (bucket.start_offset_ns, bucket.samples))
                .collect::<Vec<_>>(),
            [(0, 3), (3, 1)]
        );
        assert_eq!(record_traversals, 2 * 4);
    }

    #[test]
    fn origin_fold_does_not_reparse_samples_for_metadata() {
        let bytes = mixed_sample_perfdata();
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        std::fs::write(file.path(), &bytes).expect("write fixture");
        if let Some(path) = std::env::var_os("HOTLAP_PARSER_RED_FIXTURE") {
            std::fs::write(path, &bytes).expect("save parser RED fixture");
        }

        let options = FoldOptions {
            count_periods: true,
            inline: true,
        };
        let expected_folded =
            fold_perfdata_file_with_options(file.path(), options).expect("standalone fold");
        let expected_profile =
            summarize_perfdata_profile_file(file.path(), 3, 20).expect("legacy summary");

        let ((folded, origin), metadata_parser_calls) =
            crate::perfdata::samples::count_sample_metadata_parser_calls(|| {
                fold_perfdata_file_with_options_and_origin(file.path(), options)
                    .expect("fold and collect origin")
            });
        let actual_profile =
            summarize_perfdata_profile_file_with_origin(file.path(), 3, 20, origin)
                .expect("summary seeded from fold");

        assert_eq!(folded, expected_folded);
        assert_eq!(actual_profile, expected_profile);
        assert_eq!(
            metadata_parser_calls, 0,
            "fold origin must not parse samples again"
        );
    }

    #[test]
    fn combined_backend_collects_origin_before_deferred_sample_delivery() {
        use crate::perfdata::samples::{
            PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_IP, PERF_SAMPLE_TID, PERF_SAMPLE_TIME,
        };

        let mut attr = [0_u8; 144];
        attr[4..8].copy_from_slice(&128_u32.to_le_bytes());
        attr[16..24].copy_from_slice(&1_u64.to_le_bytes());
        attr[24..32].copy_from_slice(
            &(PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CALLCHAIN)
                .to_le_bytes(),
        );
        // perf evsel.c:3391 marks deferred callchains before queueing delivery.
        attr[40..48].copy_from_slice(&(1_u64 << 38).to_le_bytes());

        let mut payload = Vec::new();
        payload.extend(0x1000_u64.to_le_bytes());
        payload.extend(1_u32.to_le_bytes());
        payload.extend(2_u32.to_le_bytes());
        payload.extend(12_u64.to_le_bytes());
        payload.extend(3_u64.to_le_bytes());
        payload.extend(0x1000_u64.to_le_bytes());
        payload.extend(0xffff_ffff_ffff_fd80_u64.to_le_bytes());
        payload.extend(0x1040_u64.to_le_bytes());
        let bytes = perfdata(attr, vec![record(9, &payload)]);
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        std::fs::write(file.path(), &bytes).expect("write fixture");
        let runner = TestRunner;

        let expected_folded = fold_perfdata_file_with_options(
            file.path(),
            FoldOptions {
                count_periods: true,
                inline: true,
            },
        )
        .expect("standalone fold");
        let expected_profile = summarize_perfdata_profile_file(file.path(), 3, 20)
            .expect("standalone two-pass summary");
        let (actual, record_traversals) = count_file_record_at_calls(|| {
            fold_and_summarize_perfdata(
                file.path(),
                false,
                SymbolizerKind::Addr2line,
                &runner,
                3,
                20,
            )
            .expect("combined backend output")
        });

        assert_eq!(actual.0, expected_folded);
        assert_eq!(actual.1, expected_profile);
        assert_eq!(actual.1.timeline.first_sample_ns, Some(12));
        assert_eq!(record_traversals, 2);
    }

    #[test]
    fn combined_backend_stream_parser_preserves_fold_origin() {
        use crate::perfdata::samples::{PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_IP, PERF_SAMPLE_TIME};

        let mut attr = [0_u8; 144];
        attr[4..8].copy_from_slice(&128_u32.to_le_bytes());
        attr[16..24].copy_from_slice(&3_u64.to_le_bytes());
        // Without TID, folding uses the whole-stream Inferno parser.
        attr[24..32].copy_from_slice(
            &(PERF_SAMPLE_IP | PERF_SAMPLE_TIME | PERF_SAMPLE_CALLCHAIN).to_le_bytes(),
        );
        let mut payload = Vec::new();
        payload.extend(0x1000_u64.to_le_bytes());
        payload.extend(21_u64.to_le_bytes());
        payload.extend(1_u64.to_le_bytes());
        payload.extend(0x1000_u64.to_le_bytes());
        let bytes = perfdata(attr, vec![record(9, &payload)]);
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        std::fs::write(file.path(), &bytes).expect("write fixture");
        let runner = TestRunner;

        let expected_folded = fold_perfdata_file_with_options(
            file.path(),
            FoldOptions {
                count_periods: true,
                inline: true,
            },
        )
        .expect("standalone fold");
        let expected_profile = summarize_perfdata_profile_file(file.path(), 3, 20)
            .expect("standalone two-pass summary");
        let (actual, record_traversals) = count_file_record_at_calls(|| {
            fold_and_summarize_perfdata(
                file.path(),
                false,
                SymbolizerKind::Addr2line,
                &runner,
                3,
                20,
            )
            .expect("combined backend output")
        });

        assert_eq!(actual.0, expected_folded);
        assert_eq!(actual.1, expected_profile);
        assert!(
            actual.2.is_none(),
            "missing TID must omit exact worker rows"
        );
        assert_eq!(actual.1.timeline.first_sample_ns, Some(21));
        assert_eq!(record_traversals, 2);
    }

    #[test]
    fn folded_origin_matches_metadata_only_samples_and_native_time_sentinels() {
        use crate::perfdata::samples::{PERF_SAMPLE_TID, PERF_SAMPLE_TIME};

        // The earlier timestamp is physically later; zero and ~0ULL bypass
        // ordered-events queuing per ordered-events.c:199-200 but remain metadata.
        for times in [[20, 10], [u64::MAX, 0]] {
            let bytes = metadata_only_perfdata(PERF_SAMPLE_TID | PERF_SAMPLE_TIME, 7, true, &times);
            let file = tempfile::NamedTempFile::new().expect("fixture file");
            std::fs::write(file.path(), &bytes).expect("write fixture");

            let (folded, origin) = fold_perfdata_file_with_options_and_origin(
                file.path(),
                FoldOptions {
                    count_periods: true,
                    inline: true,
                },
            )
            .expect("fold plus origin");
            let expected_folded = fold_perfdata_file_with_options(
                file.path(),
                FoldOptions {
                    count_periods: true,
                    inline: true,
                },
            )
            .expect("standalone fold");
            let expected_profile = summarize_perfdata_profile_file(file.path(), 3, 20)
                .expect("standalone two-pass summary");
            let actual_profile =
                summarize_perfdata_profile_file_with_origin(file.path(), 3, 20, origin)
                    .expect("one-pass summary with fold origin");

            assert_eq!(folded, expected_folded);
            assert_eq!(actual_profile, expected_profile);
            assert_eq!(actual_profile.weighted_samples, 14);
            assert_eq!(
                actual_profile.timeline.first_sample_ns,
                Some(times.into_iter().min().unwrap())
            );
            assert_eq!(
                actual_profile
                    .timeline
                    .buckets
                    .iter()
                    .map(|bucket| bucket.start_offset_ns)
                    .collect::<Vec<_>>(),
                if times == [20, 10] {
                    vec![0, 9]
                } else {
                    vec![0, u64::MAX / 3 * 3]
                }
            );
        }
    }

    #[test]
    fn folded_origin_stays_absent_for_untimed_samples_and_preserves_lost_counts() {
        use crate::perfdata::samples::PERF_SAMPLE_TID;

        let bytes = metadata_only_perfdata(PERF_SAMPLE_TID, 9, false, &[0]);
        let mut bytes = bytes;
        let lost = record(2, &[4_u64.to_le_bytes(), 5_u64.to_le_bytes()].concat());
        let data_size = u64::from_le_bytes(bytes[48..56].try_into().unwrap()) + lost.len() as u64;
        bytes.extend(lost);
        bytes[48..56].copy_from_slice(&data_size.to_le_bytes());
        let file = tempfile::NamedTempFile::new().expect("fixture file");
        std::fs::write(file.path(), &bytes).expect("write fixture");

        let (_, origin) = fold_perfdata_file_with_options_and_origin(
            file.path(),
            FoldOptions {
                count_periods: true,
                inline: true,
            },
        )
        .expect("fold plus origin");
        let expected = summarize_perfdata_profile_file(file.path(), 3, 20)
            .expect("standalone two-pass summary");
        let actual = summarize_perfdata_profile_file_with_origin(file.path(), 3, 20, origin)
            .expect("one-pass summary with fold origin");

        assert_eq!(origin, None);
        assert_eq!(actual, expected);
        assert_eq!(actual.weighted_samples, 9);
        assert_eq!(actual.lost_records, 5);
        assert_eq!(actual.timeline.untimed_samples, 1);
    }

    fn tiny_timed_perfdata() -> Vec<u8> {
        use crate::perfdata::samples::{
            PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_IP, PERF_SAMPLE_TID, PERF_SAMPLE_TIME,
        };

        let mut attr = [0_u8; 144];
        attr[4..8].copy_from_slice(&128_u32.to_le_bytes());
        attr[16..24].copy_from_slice(&1_u64.to_le_bytes());
        attr[24..32].copy_from_slice(
            &(PERF_SAMPLE_IP | PERF_SAMPLE_TID | PERF_SAMPLE_TIME | PERF_SAMPLE_CALLCHAIN)
                .to_le_bytes(),
        );
        let mut payload = Vec::new();
        payload.extend(0x1000_u64.to_le_bytes());
        payload.extend(1_u32.to_le_bytes());
        payload.extend(2_u32.to_le_bytes());
        payload.extend(12_u64.to_le_bytes());
        payload.extend(1_u64.to_le_bytes());
        payload.extend(0x1000_u64.to_le_bytes());
        let mut record = Vec::new();
        record.extend(9_u32.to_le_bytes());
        record.extend(0_u16.to_le_bytes());
        record.extend(u16::try_from(payload.len() + 8).unwrap().to_le_bytes());
        record.extend(payload);

        let mut bytes = vec![0; 104];
        bytes[..8].copy_from_slice(b"PERFILE2");
        bytes[8..16].copy_from_slice(&104_u64.to_le_bytes());
        bytes[24..32].copy_from_slice(&104_u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&144_u64.to_le_bytes());
        bytes[40..48].copy_from_slice(&248_u64.to_le_bytes());
        bytes[48..56].copy_from_slice(&(record.len() as u64).to_le_bytes());
        bytes.extend(attr);
        bytes.extend(record);
        bytes
    }

    fn dynamic_stream_fallback_perfdata() -> Vec<u8> {
        let mut bytes = tiny_timed_perfdata();
        let mut late_sample = bytes[248..].to_vec();
        late_sample[24..32].copy_from_slice(&9_u64.to_le_bytes());
        let mut comm = Vec::new();
        comm.extend(1_u32.to_le_bytes());
        comm.extend(2_u32.to_le_bytes());
        // Inferno perf.rs:process_single_stack skips # headers; this COMM
        // requests stream replay only after the first normal sample was folded.
        comm.extend(b"#comment\0");
        bytes.extend(record(3, &comm));
        bytes.extend(late_sample);
        let data_size = bytes.len() as u64 - 248;
        bytes[48..56].copy_from_slice(&data_size.to_le_bytes());
        bytes
    }

    fn metadata_only_perfdata(
        sample_type: u64,
        default_period: u64,
        sample_id_all: bool,
        times: &[u64],
    ) -> Vec<u8> {
        let mut attr = [0_u8; 144];
        attr[4..8].copy_from_slice(&128_u32.to_le_bytes());
        // evsel.c:evsel__parse_sample initializes omitted PERIOD from attr.sample_period.
        attr[16..24].copy_from_slice(&default_period.to_le_bytes());
        attr[24..32].copy_from_slice(&sample_type.to_le_bytes());
        if sample_id_all {
            attr[40..48].copy_from_slice(&(1_u64 << 18).to_le_bytes());
        }
        let records = times
            .iter()
            .map(|time| {
                let mut payload = Vec::new();
                if sample_type & crate::perfdata::samples::PERF_SAMPLE_TID != 0 {
                    payload.extend(1_u32.to_le_bytes());
                    payload.extend(2_u32.to_le_bytes());
                }
                if sample_type & crate::perfdata::samples::PERF_SAMPLE_TIME != 0 {
                    payload.extend(time.to_le_bytes());
                }
                record(9, &payload)
            })
            .collect::<Vec<_>>();
        perfdata(attr, records)
    }

    fn mixed_sample_perfdata() -> Vec<u8> {
        use crate::perfdata::samples::{
            PERF_SAMPLE_CALLCHAIN, PERF_SAMPLE_IDENTIFIER, PERF_SAMPLE_IP, PERF_SAMPLE_TID,
            PERF_SAMPLE_TIME,
        };

        let metadata_type = PERF_SAMPLE_IDENTIFIER | PERF_SAMPLE_TID | PERF_SAMPLE_TIME;
        let rendered_type = metadata_type | PERF_SAMPLE_IP | PERF_SAMPLE_CALLCHAIN;
        let ids_offset: u64 = 104 + 2 * 144;
        let attrs = [
            mixed_attr(metadata_type, 5, ids_offset),
            mixed_attr(rendered_type, 2, ids_offset + 8),
        ];
        let records = [
            mixed_sample(22, Some(0x1000), 37),
            mixed_sample(11, None, 32),
            mixed_sample(22, Some(0x1000), 34),
            mixed_sample(22, Some(0x1000), 34),
        ];
        let data_offset = ids_offset + 16;
        let data_size = records.iter().map(Vec::len).sum::<usize>();
        let mut bytes = vec![0; 104];
        bytes[..8].copy_from_slice(b"PERFILE2");
        bytes[8..16].copy_from_slice(&104_u64.to_le_bytes());
        bytes[24..32].copy_from_slice(&104_u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&288_u64.to_le_bytes());
        bytes[40..48].copy_from_slice(&data_offset.to_le_bytes());
        bytes[48..56].copy_from_slice(&(data_size as u64).to_le_bytes());
        bytes.extend(attrs.into_iter().flatten());
        bytes.extend(11_u64.to_le_bytes());
        bytes.extend(22_u64.to_le_bytes());
        for record in records {
            bytes.extend(record);
        }
        bytes
    }

    fn mixed_attr(sample_type: u64, default_period: u64, ids_offset: u64) -> Vec<u8> {
        let mut attr = vec![0; 144];
        attr[4..8].copy_from_slice(&128_u32.to_le_bytes());
        attr[16..24].copy_from_slice(&default_period.to_le_bytes());
        attr[24..32].copy_from_slice(&sample_type.to_le_bytes());
        attr[40..48].copy_from_slice(&(1_u64 << 18).to_le_bytes());
        attr[128..136].copy_from_slice(&ids_offset.to_le_bytes());
        attr[136..144].copy_from_slice(&8_u64.to_le_bytes());
        attr
    }

    fn mixed_sample(id: u64, ip: Option<u64>, time: u64) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend(id.to_le_bytes());
        if let Some(ip) = ip {
            payload.extend(ip.to_le_bytes());
        }
        payload.extend(1_u32.to_le_bytes());
        payload.extend(2_u32.to_le_bytes());
        payload.extend(time.to_le_bytes());
        if let Some(ip) = ip {
            payload.extend(1_u64.to_le_bytes());
            payload.extend(ip.to_le_bytes());
        }
        record(9, &payload)
    }

    fn perfdata(attr: [u8; 144], records: Vec<Vec<u8>>) -> Vec<u8> {
        let data_offset = 248_u64;
        let data_size = records.iter().map(Vec::len).sum::<usize>();
        let mut bytes = vec![0; 104];
        bytes[..8].copy_from_slice(b"PERFILE2");
        bytes[8..16].copy_from_slice(&104_u64.to_le_bytes());
        bytes[24..32].copy_from_slice(&104_u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&144_u64.to_le_bytes());
        bytes[40..48].copy_from_slice(&data_offset.to_le_bytes());
        bytes[48..56].copy_from_slice(&(data_size as u64).to_le_bytes());
        bytes.extend(attr);
        for record in records {
            bytes.extend(record);
        }
        bytes
    }

    fn record(record_type: u32, payload: &[u8]) -> Vec<u8> {
        record_with_misc(record_type, 0, payload)
    }

    fn record_with_misc(record_type: u32, misc: u16, payload: &[u8]) -> Vec<u8> {
        let mut record = Vec::with_capacity(payload.len() + 8);
        record.extend(record_type.to_le_bytes());
        record.extend(misc.to_le_bytes());
        record.extend(u16::try_from(payload.len() + 8).unwrap().to_le_bytes());
        record.extend(payload);
        record
    }

    #[test]
    fn unwrap_env_command_handles_beam_flags_without_leaking_other_vars() {
        let inherited = vec![("ERL_FLAGS", "+S 2:2 +JPperf true".to_owned())];
        let cmd: Vec<String> = [
            "env",
            "ERL_COOKIE=secret",
            "ERL_FLAGS=+S 2:2 +JPperf true",
            "mix",
            "run",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let (argv, env) = unwrap_env_command(&cmd, &[]);
        assert_eq!(argv, &["mix", "run"]);
        assert_eq!(
            env,
            vec![("ERL_FLAGS".to_owned(), "+S 2:2 +JPperf true".to_owned())]
        );

        let cleared: Vec<String> = ["/usr/bin/env", "-i", "mix", "run"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (argv, env) = unwrap_env_command(&cleared, &inherited);
        assert_eq!(argv, &["mix", "run"]);
        assert_eq!(env, Vec::new());

        let unset: Vec<String> = ["env", "-u", "ERL_FLAGS", "erl"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (argv, env) = unwrap_env_command(&unset, &inherited);
        assert_eq!(argv, &["erl"]);
        assert_eq!(env, Vec::new());

        let after_ddash: Vec<String> = ["env", "--", "erl", "+JPperf", "true"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (argv, env) = unwrap_env_command(&after_ddash, &[]);
        assert_eq!(argv, &["erl", "+JPperf", "true"]);
        assert_eq!(env, Vec::new());

        let assign_after_ddash: Vec<String> = ["env", "--", "ERL_FLAGS=+JPperf true", "erl"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (argv, env) = unwrap_env_command(&assign_after_ddash, &[]);
        assert_eq!(argv, &["erl"]);
        assert_eq!(
            env,
            vec![("ERL_FLAGS".to_owned(), "+JPperf true".to_owned())]
        );

        let unknown_opt: Vec<String> = ["env", "-S", "ERL_FLAGS=+JPperf true mix"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (argv, env) = unwrap_env_command(&unknown_opt, &inherited);
        assert_eq!(argv, unknown_opt.as_slice());
        assert_eq!(
            env,
            vec![("ERL_FLAGS".to_owned(), "+S 2:2 +JPperf true".to_owned())]
        );
    }

    #[test]
    fn copy_fresh_jit_artifact_accepts_immediate_writes_and_rejects_stale_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("perf-41.map");
        let dst = dir.path().join("profile.raw.perf.data.perf-41.map");

        // Fresh files created immediately after `capture_start_time()` must be
        // accepted even on coarse-clock filesystems (e.g. ZFS / Linux VFS).
        for _ in 0..32 {
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_file(&dst);
            let started = capture_start_time();
            std::fs::write(&src, "1000 10 fresh/0\n").unwrap();
            assert!(copy_fresh_jit_artifact(&src, &dst, started, 1024, 41).unwrap());
            assert_eq!(std::fs::read_to_string(&dst).unwrap(), "1000 10 fresh/0\n");
        }

        // Files clearly predating capture start must still be rejected.
        let future_start = capture_start_time() + std::time::Duration::from_secs(5);
        let _ = std::fs::remove_file(&dst);
        assert!(!copy_fresh_jit_artifact(&src, &dst, future_start, 1024, 41).unwrap());
        assert!(!dst.exists());
    }
}
