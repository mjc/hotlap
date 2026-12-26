use std::collections::HashMap;
use std::ffi::OsStr;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::artifacts::ArtifactLayout;
use crate::backends::capabilities::{MACOS_HEAP_CAPABILITIES, validate_request_controls};
use crate::backends::{
    BackendResult, ProfileCompletion, ProfileRequest, ProfileResult, ProfilerBackend,
    WorkloadOutcome,
};
use crate::beam::memory::{DIRECT_EMULATOR_HINT, HeapCookieRedaction};
use crate::manifest::{BackendName, RunManifest};
use crate::process::{CommandOutput, CommandRunner, CommandSpec};
use crate::summary::heap::HeapProfileSummary;
use crate::tools::{LEAKS, MALLOC_HISTORY, resolve_required_tools};

const LIB_LEAKS_AT_EXIT: &str = "/usr/lib/libLeaksAtExit.dylib";

pub(crate) struct MacosHeapBackend<'a, R>(pub &'a R);

impl<R: CommandRunner> ProfilerBackend for MacosHeapBackend<'_, R> {
    fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        let started_at_unix_ms = now_ms();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        request.ensure_command_target("macos_malloc_history")?;
        validate_controls(request)?;
        // Apple's MallocStackLogging takes precedence over NoCompact and
        // can discard immediately freed allocations, even in full mode.
        if std::env::var_os("MallocStackLogging").is_some() {
            return Err("unset MallocStackLogging to record uncompacted allocation history".into());
        }
        let tool_versions = resolve_required_tools(self.0, &[LEAKS, MALLOC_HISTORY])?;
        layout.prepare()?;
        let cookies = HeapCookieRedaction::new(&request.command);
        let private = cookies
            .sensitive()
            .then(|| {
                tempfile::Builder::new()
                    .prefix("hotlap-memgraph-")
                    .tempdir()
            })
            .transpose()?;
        let graph = private.as_ref().map_or_else(
            || layout.raw_profile("memgraph"),
            |dir| dir.path().join("profile.raw.memgraph"),
        );
        let events = layout.raw_profile("malloc_history");
        let recorded = record_and_capture(self.0, request, &layout, &graph, &cookies)?;
        let (heap_summary, unmatched) = summarize_graph(
            self.0,
            &layout,
            &graph,
            &events,
            &recorded.capture_output.stderr,
            &cookies,
        )?;
        let final_cancellation = self
            .0
            .cancellation_signal()
            .or(recorded.cancellation_signal);
        let mut artifacts = layout.standard_manifest_artifacts();
        artifacts.extend([events, layout.raw_profile("leaks")]);
        if private.is_none() {
            artifacts.push(graph);
        }
        let mut diagnostics =
            completion_diagnostics(recorded.workload_output.status_code, final_cancellation);
        if unmatched > 0 {
            diagnostics.push(partial_history_note(unmatched));
        }
        if private.is_some() {
            diagnostics
                .push("Raw memgraph withheld because it can contain cookie arguments.".to_owned());
        }
        let mut manifest = RunManifest {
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
            exit_status: recorded.workload_output.status_code,
            requested_controls: request.requested_controls(),
            measurement: None,
            record_target: "command".into(),
            duration_secs: None,
            tool_versions,
            artifacts,
            diagnostics,
        };
        let workload_outcome = match recorded.workload_output.status_code {
            Some(status) => WorkloadOutcome::Completed(status),
            None if final_cancellation.is_some() => WorkloadOutcome::Interrupted,
            None => WorkloadOutcome::Incomplete,
        };
        let completion = ProfileCompletion {
            recorder_status: recorded.capture_output.status_code,
            workload: workload_outcome,
            cancellation_signal: final_cancellation,
        };
        let mut capture =
            crate::capture::CaptureRecord::from_macos_heap(&manifest, &heap_summary, completion);
        if unmatched > 0
            && let Some(series) = capture.series.first_mut()
        {
            series.coverage.status = crate::capture::CoverageStatus::Partial;
            series.coverage.notes.push(partial_history_note(unmatched));
        }
        capture.publish_manifest_and_capture(&layout, &mut manifest)?;
        Ok(ProfileResult {
            layout,
            manifest,
            completion,
        })
    }
}

struct RecordedHeapRun {
    workload_output: CommandOutput,
    capture_output: CommandOutput,
    cancellation_signal: Option<i32>,
    _stack_log_dir: tempfile::TempDir,
}

#[allow(clippy::too_many_lines)]
fn record_and_capture(
    runner: &impl CommandRunner,
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    graph: &std::path::Path,
    cookies: &HeapCookieRedaction,
) -> BackendResult<RecordedHeapRun> {
    let stack_log_dir = tempfile::Builder::new().prefix("hotlap-msl-").tempdir()?;
    let (program, args) = request
        .command
        .split_first()
        .ok_or("macos_malloc_history requires a workload command")?;
    let dyld_insert = dyld_insert_libraries(std::env::var_os("DYLD_INSERT_LIBRARIES").as_deref())?;
    let workload = CommandSpec::new(program)
        .recording()
        .args(args.iter().cloned())
        .env("MallocStackLoggingNoCompact", "1")
        .env("MallocStackLoggingDontDeleteStackLogFile", "1")
        .env(
            "MallocStackLoggingDirectory",
            stack_log_dir.path().display().to_string(),
        )
        .env("DYLD_INSERT_LIBRARIES", dyld_insert)
        .interactive();
    let launcher = crate::beam::detect::classify_launch_hint(&request.command);
    let strict_beam_launcher = matches!(
        launcher,
        Some(
            crate::beam::detect::BeamLaunchHint::Erl
                | crate::beam::detect::BeamLaunchHint::Elixir
                | crate::beam::detect::BeamLaunchHint::Iex
                | crate::beam::detect::BeamLaunchHint::Escript
                | crate::beam::detect::BeamLaunchHint::MixTest
                | crate::beam::detect::BeamLaunchHint::MixPhxServer
                | crate::beam::detect::BeamLaunchHint::MixOther
        )
    );
    let workload = if request.json || cookies.sensitive() {
        workload.capture_output()
    } else {
        workload
    };
    let mut capture_result: Option<std::io::Result<CommandOutput>> = None;
    let mut skipped_launcher_stop = false;
    let mut on_stop = |pid: u32| {
        // Capture only on the first SIGSTOP so repeated stops cannot overwrite
        // the initial memgraph; process.rs still resumes the leader with SIGCONT.
        if capture_result.is_some() {
            return Ok(());
        }
        if strict_beam_launcher && !stopped_beam_emulator(pid) {
            skipped_launcher_stop = true;
            return Ok(());
        }
        let capture = CommandSpec::new("leaks")
            .finalization()
            .args(["--noContent", "--fullStackHistory"])
            .arg(format!("--outputGraph={}", graph.display()))
            .arg(pid.to_string());
        capture_result = Some(runner.run(&capture));
        Ok(())
    };
    std::fs::write(
        layout.command_txt(),
        format!(
            "{}\n",
            crate::beam::detect::safe_command_line(&request.command)
        ),
    )?;
    let log_failure = |detail: &str,
                       skipped_launcher_stop: bool|
     -> BackendResult<RecordedHeapRun> {
        let mut safe = cookies.text(detail);
        if let Some(launcher) = launcher {
            let lifecycle = if skipped_launcher_stop {
                " A stop from an unverified launcher image was skipped."
            } else {
                ""
            };
            let _ = std::fmt::Write::write_fmt(
                &mut safe,
                format_args!(
                    "\nBEAM launcher ({}). The launched process must reach the libLeaksAtExit stop in a verified beam.smp image; the DYLD hook can be lost at an exec boundary, and a child VM may stop outside the launched process.{lifecycle} {DIRECT_EMULATOR_HINT}",
                    launcher.as_str()
                ),
            );
        }
        crate::beam::detect::write_log(layout.tool_errors_log(), format!("{safe}\n"))?;
        Err(safe.into())
    };
    let workload_output = match runner.run_with_stop_hook(&workload, &mut on_stop) {
        Ok(output) => output,
        Err(error) => {
            return log_failure(
                &format!("macos heap workload launch failed: {error}"),
                skipped_launcher_stop,
            );
        }
    };
    let cancellation_signal = runner.cancellation_signal();
    cookies.write_log(layout.stdout_log(), &workload_output.stdout)?;
    cookies.write_log(layout.stderr_log(), &workload_output.stderr)?;

    let capture_output = match capture_result {
        Some(Ok(capture)) => capture,
        Some(Err(error)) => {
            let detail = if let Some(signal) = runner.cancellation_signal().or(cancellation_signal)
            {
                format!(
                    "macos heap capture cancelled (signal {signal}) during memgraph capture (workload status {:?}): {error}",
                    workload_output.status_code,
                )
            } else {
                format!(
                    "leaks failed to capture allocation history (workload status {:?}): {error}",
                    workload_output.status_code,
                )
            };
            return log_failure(&detail, skipped_launcher_stop);
        }
        None => {
            let mut detail = missing_capture_error(
                workload_output.status_code,
                cancellation_signal,
                &workload_output.stderr,
            );
            if launcher.is_some()
                && String::from_utf8_lossy(&workload_output.stderr)
                    .contains("erl_child_setup: failed with error 9")
            {
                detail.push_str(
                    "\nOTP child setup reported a bad file descriptor under malloc stack logging. For a runtime-only capture, build the application outside the capture before profiling the emulator.",
                );
            }
            return log_failure(&detail, skipped_launcher_stop);
        }
    };
    if capture_output.status_code != Some(0) || !graph.is_file() {
        let detail = format!(
            "leaks failed to capture full allocation history (recorder status {:?}, workload status {:?}). Check that the target permits stack logging. {}",
            capture_output.status_code,
            workload_output.status_code,
            String::from_utf8_lossy(&capture_output.stderr).trim()
        );
        return log_failure(&detail, skipped_launcher_stop);
    }
    if let Err(error) = ensure_uncompacted_stderr(&String::from_utf8_lossy(&workload_output.stderr))
        .and_then(|()| ensure_uncompacted_stderr(&String::from_utf8_lossy(&capture_output.stderr)))
    {
        crate::beam::detect::write_log(layout.tool_errors_log(), error.to_string())?;
        return Err(error);
    }
    Ok(RecordedHeapRun {
        workload_output,
        capture_output,
        cancellation_signal,
        _stack_log_dir: stack_log_dir,
    })
}

#[cfg(target_os = "macos")]
fn stopped_beam_emulator(pid: u32) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let mut path = [0_u8; 4096];
    // SAFETY: the buffer is writable for its full length during proc_pidpath.
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), 4096) };
    if length <= 0 {
        return false;
    }
    let Some(end) = path.iter().position(|byte| *byte == 0) else {
        return false;
    };
    let executable = std::path::Path::new(OsStr::from_bytes(&path[..end]));
    crate::beam::detect::is_verified_beam_executable(executable)
}

#[cfg(not(target_os = "macos"))]
fn stopped_beam_emulator(_pid: u32) -> bool {
    false
}

fn completion_diagnostics(
    workload_status: Option<i32>,
    cancellation_signal: Option<i32>,
) -> Vec<String> {
    let mut diagnostics = vec![
        "Uncompacted malloc history. Peak live allocation bytes exclude VM regions.".into(),
        "Temporary allocations count process-wide immediately adjacent ALLOC/FREE pairs (matching heaptrack), including runtime and library activity alongside the workload.".into(),
    ];
    if let Some(signal) = cancellation_signal {
        diagnostics.push(format!(
            "Capture finalized after parent cancellation signal {signal} (workload status {workload_status:?})."
        ));
    } else if workload_status != Some(0) {
        diagnostics.push(format!(
            "Workload terminated with status {workload_status:?}; memgraph and allocation history were preserved."
        ));
    }
    diagnostics
}

fn dyld_insert_libraries(existing: Option<&OsStr>) -> BackendResult<String> {
    let Some(raw) = existing else {
        return Ok(LIB_LEAKS_AT_EXIT.to_string());
    };
    let text = raw
        .to_str()
        .ok_or("DYLD_INSERT_LIBRARIES contains non-UTF-8 bytes")?;
    if text.is_empty() {
        return Ok(LIB_LEAKS_AT_EXIT.to_string());
    }
    if text.split(':').any(|entry| {
        entry == LIB_LEAKS_AT_EXIT
            || entry == "libLeaksAtExit.dylib"
            || entry.ends_with("/libLeaksAtExit.dylib")
    }) {
        return Ok(text.to_string());
    }
    Ok(format!("{text}:{LIB_LEAKS_AT_EXIT}"))
}

fn missing_capture_error(
    workload_status: Option<i32>,
    cancellation_signal: Option<i32>,
    workload_stderr: &[u8],
) -> String {
    if let Some(signal) = cancellation_signal {
        return format!(
            "macos heap capture cancelled (signal {signal}) before producing a memgraph (workload status {workload_status:?})"
        );
    }
    if let Some(status) = workload_status
        && status < 0
    {
        return format!(
            "workload terminated by signal {} before reaching at-exit memgraph capture (no memgraph produced)",
            -status
        );
    }
    let stderr = String::from_utf8_lossy(workload_stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!(
            "leaks did not capture a memgraph before workload exit (workload status {workload_status:?}). Check that the target permits DYLD_INSERT_LIBRARIES and MallocStackLogging (not SIP-protected or hardened without com.apple.security.get-task-allow)."
        )
    } else {
        format!(
            "leaks did not capture a memgraph before workload exit (workload status {workload_status:?}). Check that the target permits DYLD_INSERT_LIBRARIES and MallocStackLogging (not SIP-protected or hardened without com.apple.security.get-task-allow). {stderr}"
        )
    }
}

fn partial_history_note(unmatched: u64) -> String {
    format!(
        "Partial allocation history. {unmatched} unmatched FREE events. Peak live bytes are unavailable."
    )
}

fn summarize_graph(
    runner: &impl CommandRunner,
    layout: &ArtifactLayout,
    graph: &std::path::Path,
    events: &std::path::Path,
    capture_stderr: &[u8],
    cookies: &HeapCookieRedaction,
) -> BackendResult<(HeapProfileSummary, u64)> {
    let history = runner.run(
        &CommandSpec::new("malloc_history")
            .finalization()
            .arg(graph.display().to_string())
            .args(["-allEvents", "-noContent"]),
    )?;
    cookies.write_log(events, &history.stdout)?;
    if history.status_code != Some(0) {
        let mut diagnostics = capture_stderr.to_vec();
        diagnostics.extend_from_slice(&history.stderr);
        cookies.write_log(layout.tool_errors_log(), &diagnostics)?;
        return Err(cookies
            .text(&format!(
                "malloc_history failed (status {:?}): {}",
                history.status_code,
                String::from_utf8_lossy(&history.stderr)
            ))
            .into());
    }
    let (mut summary, unmatched) = parse_history(&String::from_utf8_lossy(&history.stdout))
        .inspect_err(|error| {
            let _ = cookies.write_log(layout.tool_errors_log(), error.to_string().as_bytes());
        })?;
    let report = runner.run(
        &CommandSpec::new("leaks")
            .finalization()
            .args(["--noContent", "-q"])
            .arg(graph.display().to_string()),
    )?;
    cookies.write_log(layout.raw_profile("leaks"), &report.stdout)?;
    let mut diagnostics = capture_stderr.to_vec();
    diagnostics.extend_from_slice(&history.stderr);
    diagnostics.extend_from_slice(&report.stderr);
    cookies.write_log(layout.tool_errors_log(), &diagnostics)?;
    // leaks returns 1 for a successful scan with leaks, 0 for a clean scan.
    let leaked = leaked_bytes(&String::from_utf8_lossy(&report.stdout), report.status_code)?;
    summary.leaked_bytes = Some(leaked);
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&summary)?),
    )?;
    let totals = crate::parsers::heaptrack::render_heaptrack_summary_text(
        &crate::parsers::heaptrack::HeaptrackSummary {
            total_allocations: summary.total_allocations,
            peak_heap_bytes: summary.peak_heap_bytes,
        },
    );
    let temporary = summary
        .temporary_allocations
        .map_or_else(|| "unknown".to_string(), |value| value.to_string());
    let note = if unmatched > 0 {
        format!("{}\n", partial_history_note(unmatched))
    } else {
        String::new()
    };
    std::fs::write(
        layout.summary_txt(),
        format!(
            "{note}{totals}temporary memory allocations: {temporary} (process-wide adjacent ALLOC/FREE pairs)\nleaks reported: {leaked} bytes\n"
        ),
    )?;
    Ok((summary, unmatched))
}

fn leaked_bytes(report: &str, status: Option<i32>) -> BackendResult<u64> {
    for line in report.lines().filter(|line| line.starts_with("Process ")) {
        let Some(details) = line.strip_suffix(" total leaked bytes.") else {
            continue;
        };
        let (_, details) = details
            .split_once(": ")
            .ok_or("invalid leaks report header")?;
        let (count, bytes) = details
            .split_once(" leaks for ")
            .or_else(|| details.split_once(" leak for "))
            .ok_or("invalid leaks totals")?;
        let count = count.parse::<u64>()?;
        if status == Some(i32::from(count != 0)) {
            return Ok(bytes.parse()?);
        }
    }
    Err(format!("leaks graph analysis did not produce valid totals (status {status:?})").into())
}

fn validate_controls(request: &ProfileRequest) -> BackendResult<()> {
    validate_request_controls(request, MACOS_HEAP_CAPABILITIES)
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn ensure_uncompacted_stderr(stderr: &str) -> BackendResult<()> {
    if stderr.contains("MallocStackLogging:")
        && !stderr.contains("stack logging compaction turned off")
    {
        return Err(
            "leaks did not confirm uncompacted malloc stack history (compaction enabled or lite mode)"
                .into(),
        );
    }
    Ok(())
}

fn address(text: &str) -> BackendResult<u64> {
    Ok(u64::from_str_radix(
        text.strip_prefix("0x")
            .ok_or("invalid malloc_history address")?,
        16,
    )?)
}

fn parse_alloc_line(entry: &str) -> BackendResult<(u64, u64)> {
    let (range, rest) = entry
        .trim_start()
        .split_once(" [size=")
        .ok_or("invalid malloc_history ALLOC")?;
    let size = rest
        .split_once("]:")
        .ok_or("missing malloc_history size terminator")?
        .0
        .parse::<u64>()?;
    let start = match range.split_once('-') {
        Some((start_str, end_str)) => {
            let start = address(start_str)?;
            let end = address(end_str)?;
            let span = end
                .checked_sub(start)
                .and_then(|diff| diff.checked_add(1))
                .ok_or("invalid malloc_history address range")?;
            if span != size {
                return Err("malloc_history ALLOC range does not match size".into());
            }
            start
        }
        None => address(range)?,
    };
    Ok((start, size))
}

fn parse_history(text: &str) -> BackendResult<(HeapProfileSummary, u64)> {
    let mut live = HashMap::new();
    let mut unmatched = 0;
    let mut freed = std::collections::HashSet::new();
    let mut current = 0_u64;
    let mut peak = 0_u64;
    let mut count = 0_u64;
    let mut temporary = 0_u64;
    // Matches heaptrack's temporary allocation rule (heaptrack_interpret.cpp):
    // a FREE is temporary iff its pointer equals the immediately preceding ALLOC pointer.
    let mut last_alloc: Option<u64> = None;
    let mut has_header = false;
    let mut in_body = false;
    let mut has_footer = false;
    for line in text.lines() {
        if !has_header && line.starts_with("malloc_history Report Version:") {
            has_header = true;
            continue;
        }
        if has_header && !in_body {
            if line == "----" {
                in_body = true;
            }
            continue;
        }
        if has_header && line.starts_with("Binary Images:") {
            has_footer = true;
            break;
        }
        if let Some(entry) = line.strip_prefix("ALLOC ") {
            let (addr, size) = parse_alloc_line(entry)?;
            freed.remove(&addr);
            if live.insert(addr, size).is_some() {
                return Err("duplicate live malloc_history address".into());
            }
            current = current
                .checked_add(size)
                .ok_or("malloc_history size overflow")?;
            peak = peak.max(current);
            count += 1;
            last_alloc = Some(addr);
        } else if let Some(entry) = line.strip_prefix("FREE ") {
            let (start, _) = entry
                .trim_start()
                .split_once(':')
                .ok_or("invalid malloc_history FREE")?;
            let addr = address(start)?;
            if !freed.insert(addr) {
                return Err("duplicate malloc_history FREE without intervening allocation".into());
            }
            let Some(size) = live.remove(&addr) else {
                // A complete native export can contain a deallocation of an
                // object created before logging began. Its size is unknowable.
                if !has_header {
                    return Err("malloc_history FREE without allocation".into());
                }
                unmatched += 1;
                last_alloc = None;
                continue;
            };
            current = current
                .checked_sub(size)
                .ok_or("malloc_history size underflow")?;
            if last_alloc == Some(addr) {
                temporary += 1;
            }
            last_alloc = None;
        } else if line.starts_with("VM_ALLOC ") || line.starts_with("VM_DEALLOC ") {
            // VM region events are excluded from heap counts, peak bytes, and
            // temporary allocation adjacency (matching heaptrack's malloc stream).
        } else if has_header && !line.trim().is_empty() {
            return Err("unexpected or truncated line in malloc_history report".into());
        } else if !has_header
            && (line == "ALLOC"
                || line == "FREE"
                || line.starts_with("ALLOC\t")
                || line.starts_with("FREE\t"))
        {
            return Err("truncated malloc_history event line".into());
        }
    }
    if has_header && !in_body {
        return Err("truncated malloc_history report: missing event separator".into());
    }
    if has_header && !has_footer {
        return Err("truncated malloc_history report: missing Binary Images footer".into());
    }
    if count == 0 {
        return Err("no heap allocations in malloc_history export".into());
    }
    Ok((
        HeapProfileSummary {
            total_allocations: Some(count),
            peak_heap_bytes: (unmatched == 0).then_some(peak),
            temporary_allocations: Some(temporary),
            leaked_bytes: None,
            peak_rss_bytes: None,
            runtime_seconds: None,
        },
        unmatched,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn appends_lib_leaks_at_exit_without_duplicating_existing_entries() {
        use std::ffi::OsStr;
        assert_eq!(
            super::dyld_insert_libraries(None).unwrap(),
            "/usr/lib/libLeaksAtExit.dylib"
        );
        assert_eq!(
            super::dyld_insert_libraries(Some(OsStr::new(""))).unwrap(),
            "/usr/lib/libLeaksAtExit.dylib"
        );
        assert_eq!(
            super::dyld_insert_libraries(Some(OsStr::new("/tmp/custom.dylib"))).unwrap(),
            "/tmp/custom.dylib:/usr/lib/libLeaksAtExit.dylib"
        );
        assert_eq!(
            super::dyld_insert_libraries(Some(OsStr::new(
                "/tmp/custom.dylib:/usr/lib/libLeaksAtExit.dylib"
            )))
            .unwrap(),
            "/tmp/custom.dylib:/usr/lib/libLeaksAtExit.dylib"
        );
    }

    #[test]
    fn requires_a_native_summary_consistent_with_the_scan_status() {
        let clean = "Process 23: 0 leaks for 0 total leaked bytes.";
        assert_eq!(super::leaked_bytes(clean, Some(0)).unwrap(), 0);
        assert!(super::leaked_bytes(clean, Some(1)).is_err());
        assert!(super::leaked_bytes("failed", Some(1)).is_err());
        assert_eq!(
            super::leaked_bytes("Process 8: 2 leaks for 64 total leaked bytes.", Some(1)).unwrap(),
            64
        );
    }

    #[test]
    fn rejects_compacted_or_lite_malloc_stack_logging_stderr() {
        assert!(super::ensure_uncompacted_stderr("").is_ok());
        assert!(
            super::ensure_uncompacted_stderr(
                "leaks(1) MallocStackLogging: stack logging compaction turned off; size of log files on disk can increase rapidly\n"
            )
            .is_ok()
        );
        assert!(
            super::ensure_uncompacted_stderr(
                "leaks(1) MallocStackLogging: recording malloc and VM allocation stacks to disk using standard recorder\n"
            )
            .is_err()
        );
        assert!(
            super::ensure_uncompacted_stderr(
                "leaks(1) MallocStackLogging: recording malloc (and VM allocation) stacks using lite mode\n"
            )
            .is_err()
        );
    }

    #[test]
    fn parses_real_report_framing_and_rejects_truncation() {
        let full = "malloc_history Report Version:  2.0\nProcess: test [1]\n----\nVM_ALLOC 0x500-0x5ff [size=256]: vm\nALLOC 0x10-0x1f [size=16]: a\nVM_DEALLOC  0x500: vm\nFREE  0x10: release\nBinary Images:\n0x1000 - 0x2000 test\n";
        let (summary, unmatched) = super::parse_history(full).unwrap();
        assert_eq!(unmatched, 0);
        assert_eq!(summary.total_allocations, Some(1));
        assert_eq!(summary.peak_heap_bytes, Some(16));
        assert_eq!(summary.temporary_allocations, Some(1));

        for truncated in [
            "malloc_history Report Version:  2.0\nProcess: test [1]\n",
            "malloc_history Report Version:  2.0\n----\nALLOC 0x10-0x1f [size=16]: a\n",
            "malloc_history Report Version:  2.0\n----\nALLOC 0x10-0x1f [size=16]: a\nunexpected partial\nBinary Images:\n",
            "ALLOC 0x10-0x1f [size=16]",
            "ALLOC 0x10-0x2f [size=16]: bad range",
            "ALLOC 0x20-0x10 [size=16]: inverted",
            "ALLOC\n",
            "FREE\n",
        ] {
            assert!(
                super::parse_history(truncated).is_err(),
                "expected error for: {truncated:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_requests_before_preparing_layout_or_invoking_tools() {
        use std::sync::Mutex;

        use crate::artifacts::ArtifactLayout;
        use crate::backends::{ProfileRequest, ProfilerBackend};
        use crate::cli::{
            DEFAULT_PROFILE_DURATION_SECS, DEFAULT_SAMPLE_FREQUENCY, PerfCallGraph, PerfEvent,
            ProfileKind, SymbolizerKind,
        };
        use crate::process::{CommandOutput, CommandRunner, CommandSpec};

        #[derive(Default)]
        struct NoopRunner(Mutex<Vec<String>>);

        impl CommandRunner for NoopRunner {
            fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
                self.0.lock().unwrap().push(command.program.clone());
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
        }

        type RequestCase = (fn(&mut ProfileRequest), &'static str);

        let base_request = |out_dir| ProfileRequest {
            kind: ProfileKind::Memory,
            command: vec!["workload".to_string()],
            out_dir,
            name: None,
            json: false,
            symbols: false,
            symbolizer: SymbolizerKind::RustAddr2line,
            frequency: DEFAULT_SAMPLE_FREQUENCY,
            event: PerfEvent::Default,
            call_graph: PerfCallGraph::Dwarf,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs: DEFAULT_PROFILE_DURATION_SECS,
            offcpu_method: None,
            async_backend: None,
            tokio_console_addr: None,
        };

        let cases: &[RequestCase] = &[
            (|r| r.frequency = 100, "--frequency"),
            (|r| r.event = PerfEvent::Cycles, "--event"),
            (|r| r.call_graph = PerfCallGraph::Fp, "--call-graph"),
            (|r| r.symbolizer = SymbolizerKind::Addr2line, "--symbolizer"),
            (|r| r.duration_secs = 10, "--duration-secs"),
            (
                |r| r.offcpu_method = Some(crate::backends::offcpu::OffcpuMethod::PerfSched),
                "--offcpu-method",
            ),
            (
                |r| {
                    r.command.clear();
                    r.pid = Some(1234);
                },
                "command-driven",
            ),
        ];

        for (mutate, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            let mut request = base_request(root.path().join("reused-run"));
            let layout = ArtifactLayout::new(request.out_dir.clone());
            std::fs::create_dir_all(layout.root()).unwrap();
            let stale = [
                layout.run_json(),
                layout.summary_json(),
                layout.raw_profile("memgraph"),
            ];
            for path in &stale {
                std::fs::write(path, "old success").unwrap();
            }
            mutate(&mut request);
            let runner = NoopRunner::default();
            let error = super::MacosHeapBackend(&runner)
                .profile(&request)
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(runner.0.into_inner().unwrap(), [] as [String; 0]);
            assert!(
                stale.iter().all(|path| path.exists()),
                "wiped existing output directory for {expected}"
            );
        }
    }
}
