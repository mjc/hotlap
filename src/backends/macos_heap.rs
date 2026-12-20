use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::{
    BackendResult, ProfileCompletion, ProfileRequest, ProfileResult, ProfilerBackend,
};
use crate::manifest::{BackendName, RunManifest};
use crate::process::{CommandRunner, CommandSpec};
use crate::summary::heap::HeapProfileSummary;
use crate::tools::{LEAKS, MALLOC_HISTORY, resolve_required_tools};

pub(crate) struct MacosHeapBackend<'a, R>(pub &'a R);

impl<R: CommandRunner> ProfilerBackend for MacosHeapBackend<'_, R> {
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        let started_at_unix_ms = now_ms();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        layout.prepare()?;
        request.ensure_command_target("macos_malloc_history")?;
        // Apple's MallocStackLogging takes precedence over NoCompact and
        // can discard immediately freed allocations, even in full mode.
        if std::env::var_os("MallocStackLogging").is_some() {
            return Err("unset MallocStackLogging to record uncompacted allocation history".into());
        }
        let tool_versions = resolve_required_tools(self.0, &[LEAKS, MALLOC_HISTORY])?;
        let graph = layout.raw_profile("memgraph");
        let events = layout.raw_profile("malloc_history");
        let record = CommandSpec::new("leaks")
            .recording()
            .env("MallocStackLoggingNoCompact", "1")
            .args(["--noContent", "--fullStackHistory"])
            .arg(format!("--outputGraph={}", graph.display()))
            .args(["--atExit", "--"])
            .args(request.command.clone())
            .interactive();
        let record = if request.json {
            record.capture_output()
        } else {
            record
        };
        let output = self.0.run(&record)?;
        std::fs::write(
            layout.command_txt(),
            format!("{}\n", request.command.join(" ")),
        )?;
        std::fs::write(layout.stdout_log(), &output.stdout)?;
        std::fs::write(layout.stderr_log(), &output.stderr)?;
        if output.status_code != Some(0) || !graph.is_file() {
            let error = format!(
                "leaks --atExit failed to capture full allocation history (status {:?}). Check that the target permits stack logging and exits normally. {}",
                output.status_code,
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::write(layout.tool_errors_log(), &error)?;
            return Err(error.into());
        }
        summarize_graph(self.0, &layout, &graph, &events)?;
        let mut artifacts = layout.standard_manifest_artifacts();
        artifacts.extend([graph, events]);
        let manifest = RunManifest {
            name: request.name.clone(),
            command: request.command.clone(),
            cwd: std::env::current_dir()?,
            profile_kind: request.kind,
            requested_backend: BackendName::MacosMallocHistory,
            actual_backend: BackendName::MacosMallocHistory,
            fallback_reason: None,
            platform: "macos".into(),
            started_at_unix_ms,
            ended_at_unix_ms: Some(now_ms()),
            exit_status: output.status_code,
            requested_controls: request.requested_controls(),
            measurement: None,
            record_target: "command".into(),
            duration_secs: None,
            tool_versions,
            artifacts,
            diagnostics: vec![
                "Uncompacted malloc history. Peak live allocation bytes exclude VM regions.".into(),
            ],
        };
        std::fs::write(layout.run_json(), serde_json::to_string_pretty(&manifest)?)?;
        Ok(ProfileResult {
            layout,
            manifest,
            completion: ProfileCompletion::from_recorder(
                output.status_code,
                self.0.cancellation_signal(),
            ),
        })
    }
}

fn summarize_graph(
    runner: &impl CommandRunner,
    layout: &ArtifactLayout,
    graph: &std::path::Path,
    events: &std::path::Path,
) -> BackendResult<()> {
    let history = runner.run(
        &CommandSpec::new("malloc_history")
            .finalization()
            .arg(graph.display().to_string())
            .args(["-allEvents", "-noContent"]),
    )?;
    std::fs::write(events, &history.stdout)?;
    std::fs::write(layout.tool_errors_log(), &history.stderr)?;
    if history.status_code != Some(0) {
        return Err(format!(
            "malloc_history failed: {}",
            String::from_utf8_lossy(&history.stderr)
        )
        .into());
    }
    let summary = parse_history(&String::from_utf8_lossy(&history.stdout))?;
    std::fs::write(
        layout.summary_json(),
        serde_json::to_string_pretty(&summary)?,
    )?;
    std::fs::write(
        layout.summary_txt(),
        crate::parsers::heaptrack::render_heaptrack_summary_text(
            &crate::parsers::heaptrack::HeaptrackSummary {
                total_allocations: summary.total_allocations,
                peak_heap_bytes: summary.peak_heap_bytes,
            },
        ),
    )?;
    Ok(())
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn address(text: &str) -> BackendResult<u64> {
    Ok(u64::from_str_radix(
        text.strip_prefix("0x")
            .ok_or("invalid malloc_history address")?,
        16,
    )?)
}

fn parse_history(text: &str) -> BackendResult<HeapProfileSummary> {
    let mut live = HashMap::new();
    let mut current = 0_u64;
    let mut peak = 0;
    let mut count = 0;
    for line in text.lines() {
        if let Some(entry) = line.strip_prefix("ALLOC ") {
            let (range, rest) = entry
                .trim_start()
                .split_once(" [size=")
                .ok_or("invalid malloc_history ALLOC")?;
            let start = range.split_once('-').map_or(range, |(start, _)| start);
            let size = rest
                .split_once(']')
                .ok_or("missing malloc_history size")?
                .0
                .parse::<u64>()?;
            if live.insert(address(start)?, size).is_some() {
                return Err("duplicate live malloc_history address".into());
            }
            current = current
                .checked_add(size)
                .ok_or("malloc_history size overflow")?;
            peak = peak.max(current);
            count += 1;
        } else if let Some(entry) = line.strip_prefix("FREE ") {
            let (start, _) = entry
                .trim_start()
                .split_once(':')
                .ok_or("invalid malloc_history FREE")?;
            current -= live
                .remove(&address(start)?)
                .ok_or("malloc_history FREE without allocation")?;
        }
    }
    if count == 0 {
        return Err("no heap allocations in malloc_history export".into());
    }
    Ok(HeapProfileSummary {
        total_allocations: Some(count),
        peak_heap_bytes: Some(peak),
        temporary_allocations: None,
        leaked_bytes: None,
        peak_rss_bytes: None,
        runtime_seconds: None,
    })
}
