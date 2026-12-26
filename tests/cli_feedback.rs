use std::path::{Path, PathBuf};
use std::process::Command;

use hotlap::analysis::{AnalysisSource, validate_diff_compatibility};
use hotlap::output::{CompletionSummary, ErrorStage};

fn run_hotlap(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args(args)
        .output()
        .expect("run hotlap")
}

fn json_envelope(output: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).expect("JSON failure envelope on stdout")
}

#[test]
fn json_envelope_for_missing_input_reports_reason_stage_and_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing");
    let output = run_hotlap(&["analyze", missing.to_str().unwrap(), "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let envelope = json_envelope(&output);
    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["reason"], "missing_input");
    assert_eq!(envelope["stage"], "analyze");
    assert_eq!(envelope["exit_code"], 1);
    let path = missing.display().to_string();
    assert!(envelope["error"].as_str().unwrap().contains(&path));
}

#[test]
fn json_envelope_for_missing_categories_file_names_the_path() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("stacks.folded");
    std::fs::write(&input, "a;b 1\n").unwrap();
    let categories = root.path().join("categories.json");
    let output = run_hotlap(&[
        "analyze",
        input.to_str().unwrap(),
        "--categories",
        categories.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let envelope = json_envelope(&output);
    assert_eq!(envelope["reason"], "missing_input");
    assert_eq!(envelope["stage"], "analyze");
    assert_eq!(envelope["exit_code"], 1);
    let error = envelope["error"].as_str().unwrap();
    let path = categories.display().to_string();
    assert!(error.contains("--categories"), "{error}");
    assert!(error.contains(&path), "{error}");
}

#[test]
fn json_envelope_for_parse_error_reports_cli_parse_stage() {
    let output = run_hotlap(&["cpu", "--json", "--unknown-flag"]);
    assert_eq!(output.status.code(), Some(2));
    let envelope = json_envelope(&output);
    assert_eq!(envelope["status"], "failed");
    assert_eq!(envelope["reason"], "invalid_argument");
    assert_eq!(envelope["stage"], "cli_parse");
    assert_eq!(envelope["exit_code"], 2);
    assert!(
        envelope["error"]
            .as_str()
            .unwrap()
            .contains("--unknown-flag")
    );
    assert!(!output.stderr.is_empty(), "human error stays on stderr");
}

#[test]
fn json_envelope_for_incompatible_diff_reports_stable_reason() {
    let mut before = AnalysisSource::standalone_folded(Path::new("before.folded"));
    before.unit = "nanoseconds".to_owned();
    let mut after = AnalysisSource::standalone_folded(Path::new("after.folded"));
    after.unit = "samples".to_owned();
    let error = validate_diff_compatibility(&before, &after).unwrap_err();
    let envelope: serde_json::Value = serde_json::from_str(&hotlap::json_error_envelope_for(
        &error,
        ErrorStage::Analyze,
        1,
    ))
    .unwrap();
    assert_eq!(envelope["reason"], "incompatible_comparison");
    assert_eq!(envelope["stage"], "analyze");
    assert_eq!(envelope["exit_code"], 1);
    assert!(envelope["error"].as_str().unwrap().contains("incompatible"));
}

#[test]
fn categories_error_on_stderr_names_the_path_instead_of_a_bare_os_error() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("stacks.folded");
    std::fs::write(&input, "a;b 1\n").unwrap();
    let categories = root.path().join("categories.json");
    let output = run_hotlap(&[
        "analyze",
        input.to_str().unwrap(),
        "--categories",
        categories.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let path = categories.display().to_string();
    assert!(stderr.contains(&path), "{stderr}");
    assert!(stderr.contains("--categories"), "{stderr}");
    assert_ne!(
        stderr.trim(),
        "error: No such file or directory (os error 2)"
    );
}

#[test]
fn plumbing_summarize_names_the_missing_directory() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("missing-run");
    let output = run_hotlap(&["plumbing", "summarize", missing.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let path = missing.display().to_string();
    assert!(stderr.contains(&path), "{stderr}");
    assert!(stderr.contains("artifact directory"), "{stderr}");

    let json_output = run_hotlap(&["plumbing", "summarize", "--json", missing.to_str().unwrap()]);
    assert_eq!(json_output.status.code(), Some(1));
    let envelope = json_envelope(&json_output);
    assert_eq!(envelope["reason"], "missing_input");
    assert_eq!(envelope["stage"], "plumbing");
    let path = missing.display().to_string();
    assert!(envelope["error"].as_str().unwrap().contains(&path));
}

#[test]
fn formatted_error_strips_control_characters() {
    let error = std::io::Error::other("bad \u{1b}[31mframe\u{7}");
    let text = hotlap::output::format_cli_error(&error);
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(!text.contains('\u{7}'), "{text:?}");
    assert!(text.contains("bad"), "{text}");
    assert!(text.contains("hint:"), "{text}");
}

fn base_summary() -> CompletionSummary {
    CompletionSummary {
        kind: "cpu".to_owned(),
        backend: "linux_perf".to_owned(),
        artifact_dir: PathBuf::from("/runs/latest"),
        ..CompletionSummary::default()
    }
}

#[test]
fn summary_for_folded_artifacts_suggests_self_top() {
    let text = CompletionSummary {
        flamegraph_available: true,
        ..base_summary()
    }
    .render();
    assert!(
        text.contains("hotlap: cpu capture complete (linux_perf)"),
        "{text}"
    );
    assert!(text.contains("artifacts: /runs/latest"), "{text}");
    assert!(text.contains("quality: workload exit 0"), "{text}");
    assert!(
        text.contains("Next: hotlap analyze /runs/latest top --self"),
        "{text}"
    );
}

#[test]
fn summary_for_dual_multi_lane_suggests_the_task_lane() {
    let text = CompletionSummary {
        lane: Some("tasks_busy".to_owned()),
        flamegraph_available: true,
        ..base_summary()
    }
    .render();
    assert!(
        text.contains("Next: hotlap analyze /runs/latest --lane tasks_busy top"),
        "{text}"
    );
}

#[test]
fn summary_for_non_flamegraph_capture_suggests_plumbing_summarize() {
    let text = CompletionSummary {
        kind: "memory".to_owned(),
        backend: "heaptrack".to_owned(),
        ..base_summary()
    }
    .render();
    assert!(
        text.contains("hotlap: memory capture complete (heaptrack)"),
        "{text}"
    );
    assert!(
        text.contains("Next: hotlap plumbing summarize /runs/latest"),
        "{text}"
    );
}

#[test]
fn summary_quotes_paths_with_spaces_for_copy_paste() {
    let text = CompletionSummary {
        artifact_dir: PathBuf::from("/tmp/my run dir"),
        flamegraph_available: true,
        ..base_summary()
    }
    .render();
    assert!(text.contains("artifacts: '/tmp/my run dir'"), "{text}");
    assert!(
        text.contains("Next: hotlap analyze '/tmp/my run dir' top --self"),
        "{text}"
    );
}

#[test]
fn summary_reports_duration_limit_and_loss_without_summing() {
    let text = CompletionSummary {
        duration_limited: true,
        duration_secs: Some(5),
        loss_reported: true,
        ..base_summary()
    }
    .render();
    assert!(text.contains("duration limited after 5s"), "{text}");
    assert!(text.contains("capture may be partial"), "{text}");
    assert!(text.contains("loss counters reported"), "{text}");
    assert!(!text.contains("workload exit"), "{text}");
}

#[test]
fn summary_reports_nonzero_workload_exit() {
    let text = CompletionSummary {
        exit_code: 7,
        ..base_summary()
    }
    .render();
    assert!(text.contains("quality: workload exit 7"), "{text}");
    assert!(!text.contains("workload exit 0"), "{text}");
}

#[test]
fn summary_does_not_claim_workload_exit_when_unobserved_or_interrupted() {
    use hotlap::backends::WorkloadOutcome;
    let unobserved = CompletionSummary {
        workload_outcome: Some(WorkloadOutcome::Unobserved),
        ..base_summary()
    }
    .render();
    assert!(unobserved.contains("workload unobserved"), "{unobserved}");
    assert!(!unobserved.contains("workload exit"), "{unobserved}");

    let interrupted = CompletionSummary {
        workload_outcome: Some(WorkloadOutcome::Interrupted),
        ..base_summary()
    }
    .render();
    assert!(interrupted.contains("interrupted"), "{interrupted}");
    assert!(!interrupted.contains("workload exit"), "{interrupted}");

    let incomplete = CompletionSummary {
        workload_outcome: Some(WorkloadOutcome::Incomplete),
        ..base_summary()
    }
    .render();
    assert!(incomplete.contains("incomplete"), "{incomplete}");
    assert!(!incomplete.contains("workload exit"), "{incomplete}");
}

#[test]
fn does_not_support_overriding_classifies_as_unsupported_option_preflight() {
    let raw = hotlap::json_error_envelope(
        "macos_xctrace does not support overriding --frequency on macos; remove the flag",
    );
    let envelope: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(envelope["reason"], "unsupported_option");
    assert_eq!(envelope["stage"], "preflight");
}
#[test]
fn format_cli_error_uses_explicit_stage_and_preserves_io_kind() {
    let source = std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "source stacks (stacks.folded) declared in run.json are missing",
    );
    let error = hotlap::output::StageError::with_source(
        hotlap::output::ErrorStage::Analyze,
        Box::new(source),
    );
    let text = hotlap::output::format_cli_error(&error);
    assert!(
        text.starts_with("error: analyze: source stacks (stacks.folded)"),
        "{text}"
    );
    assert!(
        text.contains("hint: check that the input path exists"),
        "{text}"
    );
}

#[test]
fn analyze_missing_declared_stacks_matches_json_and_stderr_stage() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("run.json"),
        serde_json::json!({
            "schema_version": 1,
            "kind": "cpu",
            "actual_backend": "macos_xctrace",
            "command": ["true"],
            "started_at_unix_ms": 0,
            "artifacts": [dir.path().join("stacks.folded")]
        })
        .to_string(),
    )
    .expect("write run.json");

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let error = hotlap::run_cli_to_writers(
        [
            "hotlap",
            "analyze",
            dir.path().to_str().expect("utf8 path"),
            "top",
            "--self",
            "--json",
        ],
        &mut stdout,
        &mut stderr,
    )
    .expect_err("missing declared stacks must fail");

    let envelope: serde_json::Value = serde_json::from_slice(&stdout).expect("valid json");
    let formatted = hotlap::output::format_cli_error(&*error);
    assert_eq!(envelope["reason"], "missing_input");
    assert_eq!(envelope["stage"], "analyze");
    assert!(
        formatted.starts_with("error: analyze: "),
        "stdout={envelope}\nstderr={formatted}"
    );
}

#[test]
fn only_available_messages_classify_as_unsupported_option_preflight() {
    for msg in [
        "--async-backend is only available for async profiles",
        "--offcpu-method is only available for offcpu and async profiles",
        "--with-os-threads is only available for async profiles",
        "--tokio-console-addr is only available for async profiles",
        "`--runtime-hooks` is only supported with `cargo hotlap async`, not `cargo hotlap cpu`",
    ] {
        let raw = hotlap::json_error_envelope(msg);
        let envelope: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(envelope["reason"], "unsupported_option", "msg={msg}");
        assert_eq!(envelope["stage"], "preflight", "msg={msg}");
    }
}

#[test]
fn summary_prefixes_relative_hyphen_artifact_dir_with_dot_slash() {
    let text = CompletionSummary {
        artifact_dir: std::path::PathBuf::from("-run"),
        flamegraph_available: true,
        ..base_summary()
    }
    .render();
    assert!(text.contains("hotlap analyze ./-run top --self"), "{text}");

    let summarize_text = CompletionSummary {
        artifact_dir: std::path::PathBuf::from("-run"),
        flamegraph_available: false,
        ..base_summary()
    }
    .render();
    assert!(
        summarize_text.contains("hotlap plumbing summarize ./-run"),
        "{summarize_text}"
    );

    let lane_text = CompletionSummary {
        artifact_dir: std::path::PathBuf::from("-run"),
        lane: Some("tasks_busy".to_owned()),
        ..base_summary()
    }
    .render();
    assert!(
        lane_text.contains("hotlap analyze ./-run --lane tasks_busy top"),
        "{lane_text}"
    );
}
