//! Native `hstl` async collector backed by the stable Tokio and Rayon recorders.
//!
//! This backend launches the workload with `HOTLAP_STITCH_LOG` and
//! `HOTLAP_RUNTIME_METRICS_LOG` pointed at artifacts inside the run directory,
//! then summarizes the poll-interval stream and the runtime metrics sidecar.
//! It needs neither `console-subscriber` nor a gRPC endpoint.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use super::rayon_events::{self, RayonSummary};
use serde::Serialize;

use crate::artifacts::ArtifactLayout;
use crate::backends::async_runtime::{
    ASYNC_TASKS_SCOPE, AsyncCollector, AsyncProbeResult, AsyncRuntimeKind,
};
use crate::backends::async_scope::{AsyncInstrumentationInfo, HstlEvidence};
use crate::backends::runtime_metrics::{
    RUNTIME_METRICS_LOG_ENV, RuntimeMetricsSummary, render_runtime_metrics_text,
    summarize_runtime_metrics_path,
};
use crate::backends::task_stitch::{
    DEFAULT_LONG_POLL_THRESHOLDS_NS, STITCH_LOG_ENV, StitchLogSummary, analyze_stitch_log_path,
};
use crate::backends::{
    BackendResult, ProfileCompletion, ProfileRequest, ProfileResult, WorkloadOutcome,
};
use crate::capture::CaptureRecord;
use crate::cli::AsyncBackendChoice;
use crate::manifest::{BackendName, NativeMeasurement, RunManifest};
use crate::process::{CommandRunner, CommandSpec, RealCommandRunner};

/// Name of the HSTL poll-interval artifact inside the run directory.
pub const HSTL_STITCH_FILE: &str = "task-stitch.hstl";
/// Name of the runtime metrics sidecar artifact inside the run directory.
pub const HSTL_RUNTIME_METRICS_FILE: &str = "runtime-metrics.jsonl";

const DUAL_WAIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

const NO_DATA_WARNING: &str = "no HSTL poll intervals or runtime metrics were recorded; call flush() on shutdown and use hotlap_tokio::TaskStitchRecorder / RuntimeMetricsRecorder to write them";

/// Native async collector for the stable Tokio and Rayon HSTL recorders.
#[derive(Debug, Default)]
pub struct HstlBackend;

impl AsyncCollector for HstlBackend {
    fn backend_choice(&self) -> AsyncBackendChoice {
        AsyncBackendChoice::Hstl
    }

    fn runtime(&self) -> AsyncRuntimeKind {
        AsyncRuntimeKind::Tokio
    }

    fn probe(&self, request: &ProfileRequest) -> AsyncProbeResult {
        if request.command.is_empty() {
            return AsyncProbeResult::Unavailable {
                reason: "hstl instruments a launched workload and cannot attach to an endpoint"
                    .to_owned(),
                remediation:
                    "pass a workload after `--`, or use `--async-backend os-threads` for OS-thread profiling"
                        .to_owned(),
            };
        }
        AsyncProbeResult::Available {
            runtime: AsyncRuntimeKind::Tokio,
            endpoint: None,
            reason: "hstl task stitch collector can instrument the launched command".to_owned(),
        }
    }

    fn collect(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        self.collect_with_runner(request, &RealCommandRunner::default())
    }

    fn collect_dual(
        &self,
        request: &ProfileRequest,
        _pid_path: &Path,
        os_done: &std::sync::atomic::AtomicBool,
    ) -> BackendResult<ProfileResult> {
        while !os_done.load(Ordering::Acquire) {
            std::thread::sleep(DUAL_WAIT_INTERVAL);
        }
        let layout = ArtifactLayout::new(request.out_dir.clone());
        layout.prepare()?;
        let command_line = if request.command.is_empty() {
            "dual capture: OS worker-thread recorder owns the workload".to_owned()
        } else {
            crate::beam::detect::safe_command_line(&request.command)
        };
        std::fs::write(layout.command_txt(), format!("{command_line}\n"))?;
        let manifest = dual_manifest(request, &layout, self.runtime())?;
        Ok(ProfileResult {
            layout,
            manifest,
            // The OS recorder owns the workload in dual mode, so report a
            // successful task collector and let `combined_completion` defer to
            // the OS-thread result.
            completion: ProfileCompletion::from_recorder(Some(0), None),
        })
    }
}

impl HstlBackend {
    /// Launches `request.command` with HSTL logging enabled and summarizes the
    /// produced artifacts using `runner`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is not a command-driven workload, the
    /// workload cannot be launched, or an artifact cannot be written or
    /// summarized.
    pub fn collect_with_runner(
        &self,
        request: &ProfileRequest,
        runner: &impl CommandRunner,
    ) -> BackendResult<ProfileResult> {
        request.ensure_command_target("hstl")?;
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        layout.prepare()?;
        let stitch_path = layout.raw_profile(HSTL_STITCH_FILE);
        let metrics_path = layout.raw_profile(HSTL_RUNTIME_METRICS_FILE);
        let command = CommandSpec::new(&request.command[0])
            .args(&request.command[1..])
            .env(STITCH_LOG_ENV, stitch_path.display().to_string())
            .env(RUNTIME_METRICS_LOG_ENV, metrics_path.display().to_string())
            .capture_output();
        let command = rayon_events::LOGS
            .into_iter()
            .fold(command, |cmd, (key, file)| {
                cmd.env(key, layout.raw_profile(file).display().to_string())
            });
        let output = runner.run(&command)?;
        crate::beam::detect::write_log(layout.stdout_log(), &output.stdout)?;
        crate::beam::detect::write_log(layout.stderr_log(), &output.stderr)?;
        std::fs::write(
            layout.command_txt(),
            format!(
                "{}\n",
                crate::beam::detect::safe_command_line(&request.command)
            ),
        )?;
        crate::beam::detect::write_log(layout.tool_errors_log(), &output.stderr)?;
        let cancellation = runner.cancellation_signal();
        let completion = completion_for(output.status_code, cancellation);
        let manifest = hstl_manifest(
            request,
            &layout,
            started_at_unix_ms,
            output.status_code,
            self.runtime(),
        )?;
        finalize_hstl_artifacts(
            layout,
            request,
            manifest,
            completion,
            &stitch_path,
            &metrics_path,
        )
    }
}

/// Summary document written to `summary.json` for an HSTL capture.
#[derive(Debug, Serialize)]
pub struct HstlSummary<'a> {
    pub instrumentation: &'a AsyncInstrumentationInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stitch: Option<&'a StitchLogSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_metrics: Option<&'a RuntimeMetricsSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rayon: Option<&'a RayonSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallelism: Option<super::rayon_parallelism::Parallelism>,
    pub warnings: &'a [String],
    pub diagnostics: &'a [String],
    pub workload_outcome: WorkloadOutcome,
}

/// Finalizes HSTL artifacts (including `summary.json`, `summary.txt`, `run.json`,
/// and `capture.json`) after a standalone or dual capture.
///
/// # Errors
///
/// Returns an error if the HSTL stream or runtime metrics sidecar cannot be
/// parsed, or if writing artifacts fails.
pub fn finalize_hstl_artifacts(
    layout: ArtifactLayout,
    request: &ProfileRequest,
    manifest: RunManifest,
    completion: ProfileCompletion,
    stitch_path: &Path,
    metrics_path: &Path,
) -> BackendResult<ProfileResult> {
    finalize_hstl_artifacts_with_os_threads(
        layout,
        request,
        manifest,
        completion,
        stitch_path,
        metrics_path,
        false,
    )
}

/// Same as [`finalize_hstl_artifacts`] while recording whether OS-thread
/// stacks were captured alongside the HSTL stream.
///
/// # Errors
///
/// Returns an error if the HSTL stream or runtime metrics sidecar cannot be
/// parsed, or if writing artifacts fails.
pub fn finalize_hstl_artifacts_with_os_threads(
    layout: ArtifactLayout,
    _request: &ProfileRequest,
    mut manifest: RunManifest,
    completion: ProfileCompletion,
    stitch_path: &Path,
    metrics_path: &Path,
    has_os_threads: bool,
) -> BackendResult<ProfileResult> {
    let stitch = load_stitch_summary(stitch_path)?;
    let runtime_metrics = load_runtime_metrics(metrics_path)?;
    let rayon = rayon_events::load(&layout, has_os_threads)?;
    let truncated_tail = rayon.as_ref().is_some_and(|r| r.truncated_tail)
        || stitch
            .as_ref()
            .is_some_and(|summary| summary.truncated_tail_dropped)
        || runtime_metrics
            .as_ref()
            .is_some_and(|summary| summary.truncated_tail_dropped);
    let has_intervals = stitch.as_ref().is_some_and(|s| s.overall.count > 0);
    let mut instrumentation =
        hstl_instrumentation(stitch.as_ref(), runtime_metrics.as_ref(), has_os_threads);
    if let Some(trace) = &rayon {
        trace.write_views(&layout)?;
        instrumentation.capabilities.scheduling_delay |= trace.has_delay();
        if instrumentation.runtime == "tokio" {
            instrumentation.include_rayon(false, has_intervals || runtime_metrics.is_some());
        }
        if !trace.scheduler_events.is_empty()
            && trace.pools.is_empty()
            && !has_intervals
            && runtime_metrics.is_none()
        {
            instrumentation.instrumentation =
                super::async_scope::AsyncInstrumentationKind::RayonScheduler;
            instrumentation.coverage = super::async_scope::AsyncCoverageKind::SchedulerEvents;
        } else if !has_intervals && runtime_metrics.is_none() {
            instrumentation.instrumentation =
                super::async_scope::AsyncInstrumentationKind::RayonJobs;
        }
    }
    if instrumentation.runtime != "tokio"
        && let Some(NativeMeasurement::AsyncRuntime {
            runtime, method, ..
        }) = &mut manifest.measurement
    {
        runtime.clone_from(&instrumentation.runtime);
        match (runtime.as_str(), has_intervals) {
            (_, false) if rayon.is_some() => "rayon_events",
            (_, false) => "hstl_runtime_metrics",
            ("mixed", true) => "hstl_mixed_intervals",
            _ => "hstl_job_intervals",
        }
        .clone_into(method);
    }
    let mut warnings = instrumentation.coverage_warnings(truncated_tail);
    if !has_intervals && runtime_metrics.is_none() && rayon.is_none() {
        warnings.push(NO_DATA_WARNING.to_owned());
    }
    manifest.diagnostics.extend(warnings.iter().cloned());
    manifest.ended_at_unix_ms = Some(unix_ms_now());
    {
        let summary = HstlSummary {
            rayon: rayon.as_ref(),
            parallelism: if instrumentation.runtime == "tokio" {
                None
            } else {
                super::rayon_parallelism::analyze(
                    stitch.as_ref(),
                    runtime_metrics.as_ref(),
                    rayon.as_ref(),
                    stitch_path,
                )
            },
            instrumentation: &instrumentation,
            stitch: stitch.as_ref(),
            runtime_metrics: runtime_metrics.as_ref(),
            warnings: &warnings,
            diagnostics: &manifest.diagnostics,
            workload_outcome: completion.workload,
        };
        write_hstl_summary(
            &layout,
            &summary,
            &instrumentation,
            stitch.as_ref(),
            runtime_metrics.as_ref(),
        )?;
    }
    register_artifacts(&layout, &mut manifest, stitch_path, metrics_path);
    let capture = CaptureRecord::from_legacy_manifest(&manifest);
    capture.publish_manifest_and_capture(&layout, &mut manifest)?;
    Ok(ProfileResult {
        layout,
        manifest,
        completion,
    })
}

fn register_artifacts(
    layout: &ArtifactLayout,
    manifest: &mut RunManifest,
    stitch_path: &Path,
    metrics_path: &Path,
) {
    for path in [
        layout.run_json(),
        layout.summary_json(),
        layout.summary_txt(),
        layout
            .root()
            .join(crate::summary::rayon_views::STACKS_RAYON_QUEUE_FOLDED),
        layout
            .root()
            .join(crate::summary::rayon_views::STACKS_RAYON_CRITICAL_FOLDED),
    ] {
        if (path == layout.run_json() || path.is_file()) && !manifest.artifacts.contains(&path) {
            manifest.artifacts.push(path);
        }
    }
    for (_, file) in rayon_events::LOGS {
        let path = layout.raw_profile(file);
        if is_non_empty_file(&path) {
            manifest.artifacts.push(path);
        }
    }
    for path in [stitch_path, metrics_path] {
        if is_non_empty_file(path) && !manifest.artifacts.contains(&path.to_path_buf()) {
            manifest.artifacts.push(path.to_path_buf());
        }
    }
}

fn hstl_instrumentation(
    stitch: Option<&StitchLogSummary>,
    metrics: Option<&RuntimeMetricsSummary>,
    has_os_threads: bool,
) -> AsyncInstrumentationInfo {
    let intervals = stitch.is_some_and(|s| s.overall.count > 0);
    let jobs = stitch.is_some_and(|s| s.has_rayon_jobs);
    let tokio = stitch.is_some_and(|s| s.has_instrumented_futures || s.has_runtime_hooks);
    let mut info = AsyncInstrumentationInfo::for_hstl(HstlEvidence {
        has_runtime_metrics: metrics.is_some(),
        has_poll_intervals: intervals && (!jobs || tokio),
        has_os_threads,
        has_runtime_hooks: stitch.is_some_and(|s| s.has_runtime_hooks),
        has_tracing_spans: stitch
            .is_some_and(|s| s.has_tracing_spans || stitch_has_tracing_spans(s)),
    });
    let runtimes = metrics.map_or(&[][..], |m| m.runtimes.as_slice());
    if jobs
        || runtimes
            .iter()
            .any(super::runtime_metrics::PerRuntimeMetricsSummary::is_rayon)
    {
        let mixed = tokio || runtimes.iter().any(|r| !r.is_rayon());
        info.include_rayon(jobs && intervals, mixed);
    }
    info
}

fn load_stitch_summary(path: &Path) -> BackendResult<Option<StitchLogSummary>> {
    if !is_non_empty_file(path) {
        return Ok(None);
    }
    Ok(Some(analyze_stitch_log_path(
        path,
        &DEFAULT_LONG_POLL_THRESHOLDS_NS,
    )?))
}

fn load_runtime_metrics(path: &Path) -> BackendResult<Option<RuntimeMetricsSummary>> {
    if !is_non_empty_file(path) {
        return Ok(None);
    }
    Ok(Some(summarize_runtime_metrics_path(path)?))
}

fn stitch_has_tracing_spans(summary: &StitchLogSummary) -> bool {
    summary
        .by_task
        .iter()
        .any(|task| task.label.starts_with("[span] "))
}

fn write_hstl_summary(
    layout: &ArtifactLayout,
    summary: &HstlSummary<'_>,
    instrumentation: &AsyncInstrumentationInfo,
    stitch: Option<&StitchLogSummary>,
    runtime_metrics: Option<&RuntimeMetricsSummary>,
) -> BackendResult<()> {
    let json = serde_json::to_string_pretty(summary)?;
    std::fs::write(layout.summary_json(), format!("{json}\n"))?;
    std::fs::write(
        layout.summary_txt(),
        render_hstl_text(
            instrumentation,
            stitch,
            runtime_metrics,
            summary.rayon,
            summary.parallelism.as_ref(),
            summary.warnings,
        ),
    )?;
    Ok(())
}

fn render_hstl_text(
    instrumentation: &AsyncInstrumentationInfo,
    stitch: Option<&StitchLogSummary>,
    runtime_metrics: Option<&RuntimeMetricsSummary>,
    rayon: Option<&RayonSummary>,
    parallelism: Option<&super::rayon_parallelism::Parallelism>,
    warnings: &[String],
) -> String {
    let mut out = instrumentation.render_text();
    out.push_str("\nTask stitch\n");
    match stitch {
        Some(summary) => out.push_str(&summary.text()),
        None if instrumentation.runtime == "rayon" => {
            out.push_str("(no HSTL job intervals recorded)\n");
        }
        None => out.push_str("(no HSTL poll intervals recorded)\n"),
    }
    out.push_str("\nRuntime metrics\n");
    match runtime_metrics {
        Some(summary) => out.push_str(&render_runtime_metrics_text(summary)),
        None => out.push_str("(no runtime metrics recorded)\n"),
    }
    if let Some(trace) = rayon {
        out.push_str(&trace.text());
    }
    if let Some(report) = parallelism {
        out.push_str(&report.text());
    }
    if !warnings.is_empty() {
        out.push_str("\nWarnings\n");
        for warning in warnings {
            let _ = writeln!(out, "- {warning}");
        }
    }
    out
}

fn hstl_manifest(
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    started_at_unix_ms: u128,
    exit_status: Option<i32>,
    runtime: AsyncRuntimeKind,
) -> BackendResult<RunManifest> {
    Ok(RunManifest {
        name: request.name.clone(),
        command: request.command.clone(),
        cwd: std::env::current_dir()?,
        profile_kind: request.kind,
        requested_backend: BackendName::Hstl,
        actual_backend: BackendName::Hstl,
        fallback_reason: None,
        platform: std::env::consts::OS.to_owned(),
        started_at_unix_ms,
        ended_at_unix_ms: Some(unix_ms_now()),
        exit_status,
        requested_controls: request.requested_controls(),
        measurement: Some(async_measurement(runtime, None)),
        record_target: "command".to_owned(),
        duration_secs: None,
        tool_versions: Vec::new(),
        artifacts: layout.standard_manifest_artifacts(),
        diagnostics: vec!["hstl task stitch collector executed".to_owned()],
    })
}

fn dual_manifest(
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    runtime: AsyncRuntimeKind,
) -> BackendResult<RunManifest> {
    let now = unix_ms_now();
    Ok(RunManifest {
        name: request.name.clone(),
        command: request.command.clone(),
        cwd: std::env::current_dir()?,
        profile_kind: request.kind,
        requested_backend: BackendName::Hstl,
        actual_backend: BackendName::Hstl,
        fallback_reason: None,
        platform: std::env::consts::OS.to_owned(),
        started_at_unix_ms: now,
        ended_at_unix_ms: Some(now),
        exit_status: None,
        requested_controls: request.requested_controls(),
        measurement: Some(async_measurement(runtime, None)),
        record_target: "command_dual".to_owned(),
        duration_secs: None,
        tool_versions: Vec::new(),
        artifacts: vec![layout.command_txt()],
        diagnostics: vec![
            "hstl dual capture: OS worker-thread recorder owns the workload".to_owned(),
        ],
    })
}

fn async_measurement(
    runtime: AsyncRuntimeKind,
    dual_completion: Option<crate::manifest::DualCompletion>,
) -> NativeMeasurement {
    NativeMeasurement::AsyncRuntime {
        runtime: runtime.as_str().to_owned(),
        collector: "hstl".to_owned(),
        scope: ASYNC_TASKS_SCOPE.to_owned(),
        unit: "nanoseconds".to_owned(),
        method: "hstl_poll_intervals".to_owned(),
        dual_completion,
    }
}

fn completion_for(
    recorder_status: Option<i32>,
    cancellation_signal: Option<i32>,
) -> ProfileCompletion {
    let workload = if cancellation_signal.is_some() {
        WorkloadOutcome::Interrupted
    } else if let Some(status) = recorder_status {
        WorkloadOutcome::Completed(status)
    } else {
        WorkloadOutcome::Incomplete
    };
    ProfileCompletion {
        recorder_status,
        workload,
        cancellation_signal,
    }
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::async_runtime::AsyncProbeResult;
    use crate::cli::{PerfCallGraph, PerfEvent, ProfileKind};
    use crate::symbols::SymbolizerKind;

    fn request(dir: &Path, command: Vec<String>) -> ProfileRequest {
        ProfileRequest {
            kind: ProfileKind::Async,
            command,
            out_dir: dir.to_path_buf(),
            name: Some("hstl-test".to_owned()),
            json: false,
            symbols: false,
            symbolizer: SymbolizerKind::Addr2line,
            frequency: 99,
            event: PerfEvent::Default,
            call_graph: PerfCallGraph::Fp,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs: 0,
            offcpu_method: None,
            async_backend: Some(AsyncBackendChoice::Hstl),
            tokio_console_addr: None,
        }
    }

    fn manifest(request: &ProfileRequest) -> RunManifest {
        hstl_manifest(
            request,
            &ArtifactLayout::new(request.out_dir.clone()),
            1,
            Some(0),
            AsyncRuntimeKind::Tokio,
        )
        .expect("manifest")
    }

    fn completion() -> ProfileCompletion {
        completion_for(Some(0), None)
    }

    #[test]
    fn probe_is_available_for_a_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = HstlBackend;
        let result = backend.probe(&request(dir.path(), vec!["/bin/true".to_owned()]));
        assert!(matches!(
            result,
            AsyncProbeResult::Available {
                runtime: AsyncRuntimeKind::Tokio,
                endpoint: None,
                ..
            }
        ));
    }

    #[test]
    fn probe_is_unavailable_without_a_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = HstlBackend;
        let result = backend.probe(&request(dir.path(), Vec::new()));
        assert!(matches!(result, AsyncProbeResult::Unavailable { .. }));
    }

    #[test]
    fn finalize_warns_when_no_logs_exist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(dir.path().to_path_buf());
        layout.prepare().expect("prepare");
        let req = request(dir.path(), vec!["/bin/true".to_owned()]);
        let stitch = layout.raw_profile(HSTL_STITCH_FILE);
        let metrics = layout.raw_profile(HSTL_RUNTIME_METRICS_FILE);
        let result = finalize_hstl_artifacts(
            layout.clone(),
            &req,
            manifest(&req),
            completion(),
            &stitch,
            &metrics,
        )
        .expect("finalize");
        assert!(
            result
                .manifest
                .diagnostics
                .iter()
                .any(|line| line.contains("no HSTL poll intervals"))
        );
        let text = std::fs::read_to_string(layout.summary_txt()).expect("summary text");
        assert!(text.contains("instrumentation: none"));
        assert!(text.contains("coverage: none"));
        assert!(text.contains("(no HSTL poll intervals recorded)"));
        assert!(text.contains("(no runtime metrics recorded)"));
    }

    #[test]
    fn finalize_warns_when_logs_are_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(dir.path().to_path_buf());
        layout.prepare().expect("prepare");
        let req = request(dir.path(), vec!["/bin/true".to_owned()]);
        let stitch = layout.raw_profile(HSTL_STITCH_FILE);
        let metrics = layout.raw_profile(HSTL_RUNTIME_METRICS_FILE);
        std::fs::write(&stitch, "").expect("empty stitch log");
        std::fs::write(&metrics, "").expect("empty metrics log");
        let result = finalize_hstl_artifacts(
            layout,
            &req,
            manifest(&req),
            completion(),
            &stitch,
            &metrics,
        )
        .expect("finalize");
        assert!(
            result
                .manifest
                .diagnostics
                .iter()
                .any(|line| line.contains("no HSTL poll intervals"))
        );
    }

    #[test]
    fn finalize_reads_poll_intervals_and_runtime_metrics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(dir.path().to_path_buf());
        layout.prepare().expect("prepare");
        let req = request(dir.path(), vec!["/bin/true".to_owned()]);
        let stitch = layout.raw_profile(HSTL_STITCH_FILE);
        let metrics = layout.raw_profile(HSTL_RUNTIME_METRICS_FILE);
        std::fs::write(
            &stitch,
            concat!(
                r#"{"tid":1,"start_ns":0,"end_ns":1000,"task_id":7,"label":"worker"}"#,
                "\n",
                r#"{"tid":1,"start_ns":2000,"end_ns":5000,"task_id":7,"label":"worker"}"#,
                "\n",
            ),
        )
        .expect("stitch log");
        std::fs::write(
            &metrics,
            concat!(
                r#"{"schema_version":1,"unix_ns":100,"num_workers":2,"num_alive_tasks":3,"global_queue_depth":0,"workers":[{"worker":0,"total_busy_ns":10,"park_count":1,"park_unpark_count":2}]}"#,
                "\n",
                r#"{"schema_version":1,"unix_ns":1100,"num_workers":2,"num_alive_tasks":5,"global_queue_depth":2,"workers":[{"worker":0,"total_busy_ns":110,"park_count":3,"park_unpark_count":4}]}"#,
                "\n",
            ),
        )
        .expect("metrics log");

        let result = finalize_hstl_artifacts(
            layout.clone(),
            &req,
            manifest(&req),
            completion(),
            &stitch,
            &metrics,
        )
        .expect("finalize");

        let summary: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(layout.summary_json()).expect("summary json"),
        )
        .expect("parse summary");
        assert_eq!(
            summary["instrumentation"]["instrumentation"],
            "instrumented_futures"
        );
        assert_eq!(summary["stitch"]["overall"]["count"], 2);
        assert_eq!(summary["runtime_metrics"]["snapshot_count"], 2);
        assert_eq!(summary["workload_outcome"]["outcome"], "completed");
        assert_eq!(summary["workload_outcome"]["exit_status"], 0);
        assert!(layout.run_json().is_file());
        assert!(layout.capture_json().is_file());
        assert!(result.manifest.artifacts.contains(&stitch));
        assert!(result.manifest.artifacts.contains(&metrics));
        let text = std::fs::read_to_string(layout.summary_txt()).expect("summary text");
        assert!(text.contains("runtime metrics snapshots: 2"));
        assert!(text.contains("polls=2"));
    }

    #[test]
    fn finalize_detects_tracing_spans() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(dir.path().to_path_buf());
        layout.prepare().expect("prepare");
        let req = request(dir.path(), vec!["/bin/true".to_owned()]);
        let stitch = layout.raw_profile(HSTL_STITCH_FILE);
        std::fs::write(
            &stitch,
            concat!(
                r#"{"tid":1,"start_ns":0,"end_ns":1000,"task_id":7,"label":"[span] myapp::request"}"#,
                "\n",
            ),
        )
        .expect("stitch log");
        let metrics = layout.raw_profile(HSTL_RUNTIME_METRICS_FILE);
        let result = finalize_hstl_artifacts(
            layout.clone(),
            &req,
            manifest(&req),
            completion(),
            &stitch,
            &metrics,
        )
        .expect("finalize");
        let summary: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(layout.summary_json()).expect("summary json"),
        )
        .expect("parse summary");
        assert_eq!(
            summary["instrumentation"]["instrumentation"],
            "tracing_spans"
        );
        assert_eq!(summary["instrumentation"]["coverage"], "enabled_spans");
        assert!(
            result
                .manifest
                .diagnostics
                .iter()
                .any(|line| line.contains("tracing spans may include"))
        );
    }

    #[test]
    fn mixed_capture_distinguishes_interval_sources_from_pool_metrics() {
        let mut stitch = StitchLogSummary {
            has_rayon_jobs: true,
            ..StitchLogSummary::default()
        };
        stitch.overall.count = 2;
        let jobs = hstl_instrumentation(Some(&stitch), None, true);
        assert_eq!(jobs.runtime, "rayon");
        assert!(jobs.capabilities.job_intervals);
        assert!(!jobs.capabilities.poll_intervals);
        assert!(jobs.capabilities.os_thread_attribution);

        stitch.has_instrumented_futures = true;
        let mixed = hstl_instrumentation(Some(&stitch), None, false);
        assert_eq!(mixed.runtime, "mixed");
        assert!(mixed.capabilities.job_intervals);
        assert!(mixed.capabilities.poll_intervals);
        assert!(!mixed.capabilities.runtime_wide_task_observation);
    }

    #[test]
    fn finalize_uses_header_runtime_hooks_flag_without_spawn_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = ArtifactLayout::new(dir.path().to_path_buf());
        layout.prepare().expect("prepare");
        let req = request(dir.path(), vec!["/bin/true".to_owned()]);
        let stitch = layout.raw_profile(HSTL_STITCH_FILE);
        let metrics = layout.raw_profile(HSTL_RUNTIME_METRICS_FILE);

        let mut buf = vec![0_u8; 32];
        buf[0..4].copy_from_slice(b"HSTL");
        buf[4] = 2;
        buf[5] = 1 << 2; // runtime_hooks provenance flag
        buf[8..24].copy_from_slice(&1_700_000_000_000_000_000_u128.to_le_bytes());
        buf[24..28].copy_from_slice(&1_u32.to_le_bytes());
        buf[28..32].copy_from_slice(&1_u32.to_le_bytes());
        let label = b"runtime_task";
        buf.push(1); // TAG_LABEL_DEF
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&u16::try_from(label.len()).unwrap().to_le_bytes());
        buf.extend_from_slice(label);
        buf.push(5); // TAG_TID_DEF
        buf.extend_from_slice(&0_u16.to_le_bytes());
        buf.extend_from_slice(&42_u64.to_le_bytes());
        buf.push(2); // TAG_POLL_COMPACT
        buf.push(0);
        buf.extend_from_slice(&0_u16.to_le_bytes());
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&1_000_u32.to_le_bytes());
        buf.extend_from_slice(&1_u32.to_le_bytes());
        buf.extend_from_slice(&0_u64.to_le_bytes());
        std::fs::write(&stitch, buf).expect("stitch log");

        let dual = dual_manifest(&req, &layout, AsyncRuntimeKind::Tokio).expect("dual manifest");
        let result = finalize_hstl_artifacts_with_os_threads(
            layout.clone(),
            &req,
            dual,
            completion(),
            &stitch,
            &metrics,
            true,
        )
        .expect("finalize");

        let summary: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(layout.summary_json()).expect("summary json"),
        )
        .expect("parse summary");
        assert_eq!(summary["stitch"]["spawn_events"], 0);
        assert_eq!(summary["stitch"]["has_runtime_hooks"], true);
        assert_eq!(
            summary["instrumentation"]["instrumentation"],
            "runtime_hooks"
        );
        assert_eq!(summary["instrumentation"]["coverage"], "runtime_wide");
        assert_eq!(summary["instrumentation"]["tokio_unstable"], true);
        assert!(result.manifest.artifacts.contains(&layout.run_json()));
        assert!(result.manifest.artifacts.contains(&layout.summary_json()));
        assert!(result.manifest.artifacts.contains(&layout.summary_txt()));
    }

    #[test]
    fn completion_for_prioritizes_cancellation_over_exit_status() {
        let interrupted = completion_for(Some(0), Some(130));
        assert_eq!(interrupted.workload, WorkloadOutcome::Interrupted);
        assert_eq!(interrupted.cancellation_signal, Some(130));
        assert_eq!(interrupted.recorder_status, Some(0));

        let completed = completion_for(Some(7), None);
        assert_eq!(completed.workload, WorkloadOutcome::Completed(7));
        assert_eq!(completed.cancellation_signal, None);
    }
}
