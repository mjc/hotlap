use std::path::Path;

use hotlap::analysis::{
    AnalysisCapabilities, AnalysisSource, AnalysisSourceKind, PROFILE_REPORT_SCHEMA_VERSION,
    analyze_folded_stacks, analyze_input, render_analysis_report,
};
use serde_json::Value;

#[test]
fn folded_analysis_preserves_weights_recursion_syscalls_and_order_independence() {
    let forward = "\
# comment ignored
app;work;helper;work 60
app;__x64_sys_read;__ia32_sys_read 20

app;work 15
app;work 5
";
    let reversed = "\
app;work 5
app;__x64_sys_read;__ia32_sys_read 20
app;work;helper;work 60
app;work 15
";
    let source = AnalysisSource {
        kind: AnalysisSourceKind::FoldedStacks,
        path: "sample.folded".to_owned(),
        lane: None,
        scope: None,
        quantity: "cpu_time".to_owned(),
        unit: "cycles".to_owned(),
        count_basis: "weight".to_owned(),
        event_kind: "cycles".to_owned(),
    };
    let caps = AnalysisCapabilities::standalone_folded();
    let a = analyze_folded_stacks(forward, source.clone(), caps).unwrap();
    let b = analyze_folded_stacks(reversed, source, caps).unwrap();
    assert_eq!(a, b);
    assert_eq!(a.schema_version, PROFILE_REPORT_SCHEMA_VERSION);
    assert_eq!(a.total_samples, 100);
    let recursion = a.recursion.as_ref().unwrap();
    assert_eq!(recursion.recursive_entries, 1);
    assert_eq!(recursion.recursive_symbols, 1);
    assert_eq!(recursion.max_depth, 4);

    let work_inclusive = a.inclusive.iter().find(|e| e.name == "work").unwrap();
    assert_eq!(work_inclusive.samples, 80);
    assert!((work_inclusive.percent - 80.0).abs() < f64::EPSILON);

    let work_raw = a
        .raw_depth_inclusive
        .as_ref()
        .unwrap()
        .iter()
        .find(|e| e.name == "work")
        .unwrap();
    assert_eq!(work_raw.samples, 140);
    assert!((work_raw.percent - 140.0).abs() < f64::EPSILON);

    let work_self = a.self_samples.iter().find(|e| e.name == "work").unwrap();
    assert_eq!(work_self.samples, 80);
    assert_eq!(
        a.self_samples.iter().map(|e| e.samples).sum::<u64>(),
        a.total_samples
    );

    assert_eq!(a.any_syscall_samples, 20);
    assert_eq!(a.syscalls.len(), 1);
    assert_eq!(a.syscalls[0].name, "read");
    assert_eq!(a.syscalls[0].samples, 20);
}

#[test]
fn folded_analysis_keeps_u64_max_weights_and_handles_u128_raw_recursion() {
    let folded = format!("app;work;work {}\n", u64::MAX);
    let analysis = analyze_folded_stacks(
        &folded,
        AnalysisSource::standalone_folded(Path::new("big.folded")),
        AnalysisCapabilities::standalone_folded(),
    )
    .unwrap();
    assert_eq!(analysis.total_samples, u64::MAX);
    assert_eq!(analysis.inclusive[0].samples, u64::MAX);
    assert_eq!(analysis.self_samples.len(), 1);
    assert_eq!(analysis.self_samples[0].name, "work");
    assert_eq!(analysis.self_samples[0].samples, u64::MAX);
    let work_raw = analysis
        .raw_depth_inclusive
        .as_ref()
        .unwrap()
        .iter()
        .find(|e| e.name == "work")
        .unwrap();
    assert_eq!(work_raw.samples, u128::from(u64::MAX) * 2);
    assert!((work_raw.percent - 200.0).abs() < f64::EPSILON);
    assert!(
        analysis
            .warnings
            .iter()
            .any(|warning| warning.contains("unit is unspecified"))
    );
}

#[test]
fn folded_analysis_preserves_spaces_and_task_text_inside_frame_names() {
    let folded = "[task 1] fetch%3Ba 42;poll 120\n[task 2] idle 30\n";
    let analysis = analyze_folded_stacks(
        folded,
        AnalysisSource::standalone_folded(Path::new("tasks.folded")),
        AnalysisCapabilities::standalone_folded(),
    )
    .unwrap();
    assert_eq!(analysis.total_samples, 150);
    assert!(
        analysis
            .inclusive
            .iter()
            .any(|e| e.name == "[task 1] fetch%3Ba 42" && e.samples == 120)
    );
    assert!(
        analysis
            .self_samples
            .iter()
            .any(|e| e.name == "[task 2] idle" && e.samples == 30)
    );
}

#[test]
fn folded_analysis_rejects_malformed_and_overflowing_inputs() {
    for bad in [
        "",
        "   \n# only comments\n",
        "app;work 0\n",
        "not a folded line\n",
        "app;work -5\n",
        "app;work 1.5\n",
        "app;work +5\n",
        " 10\n",
        "app;work 18446744073709551616\n",
        "app;work 18446744073709551615\nother 1\n",
    ] {
        let err = analyze_folded_stacks(
            bad,
            AnalysisSource::standalone_folded(Path::new("bad.folded")),
            AnalysisCapabilities::standalone_folded(),
        )
        .expect_err(&format!("should reject {bad:?}"));
        assert_ne!(err.to_string(), "");
    }
}

#[test]
fn bad_or_missing_source_stacks_never_silently_fall_back_to_svg() {
    let dir = tempfile::tempdir().unwrap();
    write_svg(&dir.path().join("flamegraph.svg"), &["app;work 100"]);

    // Case 1: corrupt `stacks.folded` exists alongside valid `flamegraph.svg`.
    std::fs::write(dir.path().join("stacks.folded"), "not valid folded data\n").unwrap();
    let err = analyze_input(dir.path(), None)
        .expect_err("corrupt stacks.folded must not fall back to SVG");
    assert!(err.to_string().contains("line 1"), "{err}");

    // Case 2: empty `stacks.folded` exists alongside valid `flamegraph.svg`.
    std::fs::write(dir.path().join("stacks.folded"), "").unwrap();
    let err =
        analyze_input(dir.path(), None).expect_err("empty stacks.folded must not fall back to SVG");
    assert!(err.to_string().contains("no non-zero weights"), "{err}");

    // Case 3: `run.json` declares `stacks.folded`, but the file is missing.
    std::fs::remove_file(dir.path().join("stacks.folded")).unwrap();
    std::fs::write(
        dir.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "cpu",
            "measurement": { "source": "xctrace", "template": "CPU Profiler", "weight_unit": "cycles" },
            "requested_controls": { "symbols": true },
            "artifacts": ["run.json", "stacks.folded", "flamegraph.svg"]
        })
        .to_string(),
    )
    .unwrap();
    let err = analyze_input(dir.path(), None)
        .expect_err("missing declared stacks.folded must not fall back to SVG");
    assert!(err.to_string().contains("stacks.folded"), "{err}");
    assert!(err.to_string().contains("flamegraph.svg"), "{err}");
}

#[test]
fn run_dir_metadata_sets_explicit_units_and_capabilities_across_backends() {
    // macOS xctrace with fractional fallback in summary.json overriding run.json unit.
    let xctrace_dir = tempfile::tempdir().unwrap();
    std::fs::write(xctrace_dir.path().join("stacks.folded"), "main;work 42\n").unwrap();
    std::fs::write(
        xctrace_dir.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "cpu",
            "measurement": { "source": "xctrace", "template": "Time Profiler", "weight_unit": "nanoseconds" },
            "requested_controls": { "symbols": true },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        xctrace_dir.path().join("summary.json"),
        serde_json::json!({ "profile": { "weight_unit": "samples" } }).to_string(),
    )
    .unwrap();
    let xctrace = analyze_input(xctrace_dir.path(), None).unwrap();
    assert_eq!(xctrace.source.unit, "samples");
    assert_eq!(xctrace.source.count_basis, "samples");
    assert_eq!(xctrace.source.event_kind, "cpu");
    assert_eq!(xctrace.warnings, [] as [std::string::String; 0]);

    // Linux perf with explicit loss counters and `default` event (unit stays unknown).
    let perf_dir = tempfile::tempdir().unwrap();
    std::fs::write(perf_dir.path().join("stacks.folded"), "main;work 100\n").unwrap();
    std::fs::write(
        perf_dir.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "linux_perf",
            "profile_kind": "cpu",
            "measurement": { "source": "perf", "frequency": 997, "event": "default", "call_graph": "dwarf" },
            "requested_controls": { "symbols": false },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        perf_dir.path().join("summary.json"),
        serde_json::json!({
            "profile": {
                "lost_records": 0,
                "lost_samples": 1,
                "dropped_samples": 2
            }
        })
        .to_string(),
    )
    .unwrap();
    let perf = analyze_input(perf_dir.path(), None).unwrap();
    assert_eq!(perf.source.unit, "unknown");
    assert_eq!(perf.source.count_basis, "period_weight");
    assert_eq!(perf.source.event_kind, "default");
    assert!(perf.capabilities.has_loss_metadata);
    assert_eq!(perf.capabilities.has_symbols, Some(false));

    // Dual async directory: requires `--lane`, exposes explicit scopes and rejects incompatible diffs.
    let dual_dir = tempfile::tempdir().unwrap();
    write_dual_async_fixture(dual_dir.path());
    assert_dual_async_lanes_and_incompatible_diff(xctrace_dir.path(), dual_dir.path());
}

fn write_dual_async_fixture(root: &Path) {
    std::fs::write(root.join("stacks.tasks.busy.folded"), "task;work 120\n").unwrap();
    std::fs::write(
        root.join("stacks.tasks.scheduled.folded"),
        "task;wait 300\n",
    )
    .unwrap();
    std::fs::write(root.join("stacks.folded"), "worker;poll 50\n").unwrap();
    let os_dir = root.join("os_threads");
    std::fs::create_dir(&os_dir).unwrap();
    std::fs::write(
        os_dir.join("run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "async",
            "measurement": { "source": "xctrace", "template": "CPU Profiler", "weight_unit": "cycles" },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("run.json"),
        serde_json::json!({
            "actual_backend": "tokio_console",
            "profile_kind": "async",
            "record_target": "command_dual",
            "artifacts": ["stacks.tasks.busy.folded", "stacks.tasks.scheduled.folded", "stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
}

fn assert_dual_async_lanes_and_incompatible_diff(xctrace_dir: &Path, dual_dir: &Path) {
    let missing_lane = hotlap::run_cli(["hotlap", "analyze", dual_dir.to_str().unwrap()])
        .expect_err("multi-lane directory requires --lane");
    assert!(
        missing_lane.to_string().contains("--lane"),
        "{missing_lane}"
    );
    assert!(
        missing_lane.to_string().contains("tasks_busy"),
        "{missing_lane}"
    );

    let busy = hotlap::run_cli([
        "hotlap",
        "analyze",
        dual_dir.to_str().unwrap(),
        "--lane",
        "tasks_busy",
        "--json",
    ])
    .unwrap();
    let busy_json: Value = serde_json::from_str(&busy.stdout).unwrap();
    assert_eq!(busy_json["source"]["lane"], "tasks_busy");
    assert_eq!(busy_json["source"]["unit"], "nanoseconds");
    assert_eq!(busy_json["capabilities"]["has_async_tasks"], true);
    assert_eq!(busy_json["capabilities"]["has_sched_waits"], false);
    assert_eq!(busy_json["total_samples"], 120);

    let sched = analyze_input(dual_dir, Some("tasks_scheduled")).unwrap();
    assert_eq!(sched.source.unit, "nanoseconds");
    assert!(sched.capabilities.has_sched_waits);

    let os_threads = analyze_input(dual_dir, Some("os_threads")).unwrap();
    assert_eq!(os_threads.source.unit, "cycles");
    assert_eq!(os_threads.total_samples, 50);

    // Diffing samples (xctrace_dir) vs nanoseconds (other_dir) must fail via CLI.
    let nanos_dir = tempfile::tempdir().unwrap();
    std::fs::write(nanos_dir.path().join("stacks.folded"), "main;work 42\n").unwrap();
    std::fs::write(
        nanos_dir.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "offcpu",
            "profile_kind": "offcpu",
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        nanos_dir.path().join("summary.json"),
        serde_json::json!({ "weight_unit": "nanoseconds" }).to_string(),
    )
    .unwrap();
    let diff_err = hotlap::run_cli([
        "hotlap",
        "analyze",
        xctrace_dir.to_str().unwrap(),
        "diff",
        nanos_dir.path().to_str().unwrap(),
    ])
    .expect_err("diff across incompatible units must fail");
    assert!(diff_err.to_string().contains("incompatible"), "{diff_err}");

    // Comparing the same named lane across a multi-lane directory succeeds.
    let same_lane = hotlap::run_cli([
        "hotlap",
        "analyze",
        dual_dir.to_str().unwrap(),
        "diff",
        dual_dir.to_str().unwrap(),
        "--lane",
        "tasks_busy",
        "--json",
    ])
    .unwrap();
    let same_lane_json: Value = serde_json::from_str(&same_lane.stdout).unwrap();
    assert_eq!(same_lane_json.as_array().unwrap().len(), 0);

    // Incompatible scopes are also rejected directly.
    let scope_err =
        hotlap::analysis::validate_diff_compatibility(&busy_source(&busy_json), &sched.source)
            .expect_err("diff across incompatible scopes must fail");
    assert!(
        scope_err.to_string().contains("incompatible"),
        "{scope_err}"
    );
}

fn busy_source(json: &Value) -> AnalysisSource {
    AnalysisSource {
        kind: AnalysisSourceKind::FoldedStacks,
        path: json["source"]["path"].as_str().unwrap().to_owned(),
        lane: json["source"]["lane"].as_str().map(str::to_owned),
        scope: json["source"]["scope"].as_str().map(str::to_owned),
        quantity: json["source"]["quantity"].as_str().unwrap().to_owned(),
        unit: json["source"]["unit"].as_str().unwrap().to_owned(),
        count_basis: json["source"]["count_basis"].as_str().unwrap().to_owned(),
        event_kind: json["source"]["event_kind"].as_str().unwrap().to_owned(),
    }
}

#[test]
fn text_and_json_outputs_stay_consistent_for_folded_and_legacy_svg() {
    let dir = tempfile::tempdir().unwrap();
    let folded_path = dir.path().join("cpu.folded");
    std::fs::write(&folded_path, "app;work 80\napp;__x64_sys_read 20\n").unwrap();
    let analysis = analyze_input(&folded_path, None).unwrap();
    let json: Value =
        serde_json::from_str(&render_analysis_report(&analysis, true).unwrap()).unwrap();
    let text = render_analysis_report(&analysis, false).unwrap();
    assert_eq!(json["total_samples"], 100);
    assert!(text.starts_with("100 units (unit: unknown)\n"), "{text}");
    assert!(text.contains("Source: folded_stacks"), "{text}");
    assert!(text.contains("Recursion: 0 recursive rows, 0 recursive symbols, max depth 2"));
    assert!(text.contains("Any syscall: 20 units (unit: unknown)"));

    let svg_path = dir.path().join("legacy.svg");
    write_svg(&svg_path, &["app;work 80", "app;__x64_sys_read 20"]);
    let svg_out =
        hotlap::run_cli(["hotlap", "analyze", svg_path.to_str().unwrap(), "top"]).unwrap();
    assert!(
        svg_out.stderr.contains("legacy SVG fallback"),
        "{}",
        svg_out.stderr
    );
}

#[test]
fn wrong_extension_content_is_rejected_without_switching_parsers() {
    let dir = tempfile::tempdir().unwrap();
    let svg_with_folded = dir.path().join("wrong.svg");
    std::fs::write(&svg_with_folded, "app;work 100\n").unwrap();
    assert!(analyze_input(&svg_with_folded, None).is_err());

    let folded_with_svg = dir.path().join("wrong.folded");
    write_svg(&folded_with_svg, &["app;work 100"]);
    assert!(analyze_input(&folded_with_svg, None).is_err());
}

fn write_svg(path: &Path, stacks: &[&str]) {
    let mut svg = Vec::new();
    let mut options = inferno::flamegraph::Options::default();
    options.min_width = 0.0;
    inferno::flamegraph::from_lines(&mut options, stacks.iter().copied(), &mut svg).unwrap();
    std::fs::write(path, svg).unwrap();
}

#[test]
fn empty_frame_segments_are_rejected_with_line_number() {
    for bad in ["app; 12\n", "app;;worker 8\n", ";worker 4\n", "; 10\n"] {
        let err = analyze_folded_stacks(
            bad,
            AnalysisSource::standalone_folded(Path::new("empty_frame.folded")),
            AnalysisCapabilities::standalone_folded(),
        )
        .expect_err(&format!("should reject {bad:?}"));
        assert!(err.to_string().contains("line 1"), "{err}");
        assert!(err.to_string().contains("empty frame"), "{err}");
    }
}

#[test]
fn diff_rejects_same_unit_incompatible_quantities_and_scopes() {
    let cpu_perf = tempfile::tempdir().unwrap();
    std::fs::write(cpu_perf.path().join("stacks.folded"), "main;work 100\n").unwrap();
    std::fs::write(
        cpu_perf.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "linux_perf",
            "profile_kind": "cpu",
            "measurement": { "event": "cpu-clock" },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();

    let cpu_xctrace = tempfile::tempdir().unwrap();
    std::fs::write(cpu_xctrace.path().join("stacks.folded"), "main;work 100\n").unwrap();
    std::fs::write(
        cpu_xctrace.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "cpu",
            "measurement": { "weight_unit": "nanoseconds" },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        cpu_xctrace.path().join("summary.json"),
        serde_json::json!({ "profile": { "weight_unit": "nanoseconds" } }).to_string(),
    )
    .unwrap();

    let offcpu = tempfile::tempdir().unwrap();
    std::fs::write(offcpu.path().join("stacks.folded"), "main;work 100\n").unwrap();
    std::fs::write(
        offcpu.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "offcpu",
            "profile_kind": "offcpu",
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        offcpu.path().join("summary.json"),
        serde_json::json!({
            "weight_unit": "nanoseconds",
            "scope": "workload_process_and_threads"
        })
        .to_string(),
    )
    .unwrap();

    // Compatible cross-backend CPU time in nanoseconds succeeds.
    hotlap::run_cli([
        "hotlap",
        "analyze",
        cpu_perf.path().to_str().unwrap(),
        "diff",
        cpu_xctrace.path().to_str().unwrap(),
    ])
    .unwrap();

    // Incompatible CPU time vs off-CPU time in nanoseconds fails.
    let err = hotlap::run_cli([
        "hotlap",
        "analyze",
        cpu_perf.path().to_str().unwrap(),
        "diff",
        offcpu.path().to_str().unwrap(),
    ])
    .expect_err("cpu-clock vs offcpu must fail even when both use nanoseconds");
    assert!(err.to_string().contains("incompatible quantities"), "{err}");
}

#[test]
fn malformed_manifest_and_non_file_sources_never_fall_back_to_svg() {
    let dir = tempfile::tempdir().unwrap();
    write_svg(&dir.path().join("flamegraph.svg"), &["app;work 100"]);

    // Non-array artifacts declaration.
    std::fs::write(
        dir.path().join("run.json"),
        r#"{"actual_backend":"linux_perf","artifacts":"stacks.folded"}"#,
    )
    .unwrap();
    assert!(analyze_input(dir.path(), None).is_err());

    // Non-string entry in artifacts array.
    std::fs::write(
        dir.path().join("run.json"),
        r#"{"actual_backend":"linux_perf","artifacts":[{"path":"stacks.folded"}]}"#,
    )
    .unwrap();
    assert!(analyze_input(dir.path(), None).is_err());

    // Unrecognized folded filename declared in artifacts (missing AND present valid/malformed).
    std::fs::write(
        dir.path().join("run.json"),
        r#"{"actual_backend":"linux_perf","artifacts":["custom.folded","flamegraph.svg"]}"#,
    )
    .unwrap();
    assert!(analyze_input(dir.path(), None).is_err());
    std::fs::write(dir.path().join("custom.folded"), "main;work 100\n").unwrap();
    assert!(analyze_input(dir.path(), None).is_err());
    std::fs::write(dir.path().join("custom.folded"), "not valid folded\n").unwrap();
    assert!(analyze_input(dir.path(), None).is_err());
    std::fs::remove_file(dir.path().join("custom.folded")).unwrap();

    // Explicit null artifacts list is malformed.
    std::fs::write(
        dir.path().join("run.json"),
        r#"{"actual_backend":"linux_perf","artifacts":null}"#,
    )
    .unwrap();
    assert!(analyze_input(dir.path(), None).is_err());

    // Missing declared sibling with --lane must not fall back to SVG.
    std::fs::write(
        dir.path().join("run.json"),
        r#"{"actual_backend":"tokio_console","artifacts":["stacks.tasks.busy.folded","flamegraph.svg"]}"#,
    )
    .unwrap();
    assert!(analyze_input(dir.path(), Some("tasks_scheduled")).is_err());

    // Directory named stacks.folded without run.json must not fall back to SVG.
    std::fs::remove_file(dir.path().join("run.json")).unwrap();
    std::fs::create_dir(dir.path().join("stacks.folded")).unwrap();
    assert!(analyze_input(dir.path(), None).is_err());
    std::fs::remove_dir(dir.path().join("stacks.folded")).unwrap();

    // Dangling symlink named stacks.folded must not fall back to SVG.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            dir.path().join("does-not-exist.folded"),
            dir.path().join("stacks.folded"),
        )
        .unwrap();
        assert!(analyze_input(dir.path(), None).is_err());
    }
}

#[test]
fn task_and_native_frame_normalization_matches_unpruned_svg() {
    use hotlap::flamegraph::{
        BuiltinFlamegraphRenderer, MultiLaneFlamegraphRequest, render::FlamegraphLane,
    };

    let dir = tempfile::tempdir().unwrap();
    let folded_tasks = "fetch%3Ba 42;load%25done 100\n";
    std::fs::write(dir.path().join("stacks.tasks.busy.folded"), folded_tasks).unwrap();
    BuiltinFlamegraphRenderer
        .render_lanes(&MultiLaneFlamegraphRequest {
            title: "tasks".into(),
            subtitle: None,
            lanes: vec![FlamegraphLane {
                id: "tasks_busy".into(),
                title: "tasks_busy".into(),
                scope: "tasks_busy".into(),
                unit: "nanoseconds".into(),
                count_name: "ns".into(),
                folded_stacks: folded_tasks.to_owned(),
            }],
            output: dir.path().join("flamegraph.svg"),
        })
        .unwrap();

    let from_folded = analyze_input(dir.path(), Some("tasks_busy")).unwrap();
    let from_svg = analyze_input(&dir.path().join("flamegraph.svg"), Some("tasks_busy")).unwrap();
    assert_eq!(from_folded.inclusive, from_svg.inclusive);
    assert!(
        from_folded
            .inclusive
            .iter()
            .any(|e| e.name == "fetch;a 42" && e.samples == 100)
    );
    assert!(
        from_folded
            .self_samples
            .iter()
            .any(|e| e.name == "load%done" && e.samples == 100)
    );

    let native_dir = tempfile::tempdir().unwrap();
    let native_folded = "outer;inner_[i];__x64_sys_read_[k] 75\n";
    std::fs::write(native_dir.path().join("stacks.folded"), native_folded).unwrap();
    let native = analyze_input(native_dir.path(), None).unwrap();
    assert!(native.inclusive.iter().any(|e| e.name == "inner"));
    assert_eq!(native.syscalls.len(), 1);
    assert_eq!(native.syscalls[0].name, "read");
    assert_eq!(native.syscalls[0].samples, 75);
}

#[test]
fn missing_xctrace_summary_reports_unknown_unit_and_warning() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stacks.folded"), "main;work 42\n").unwrap();
    std::fs::write(
        dir.path().join("run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "cpu",
            "measurement": { "weight_unit": "nanoseconds" },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    let report = analyze_input(dir.path(), None).unwrap();
    assert_eq!(report.source.quantity, "unknown");
    assert_eq!(report.source.unit, "unknown");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("xctrace summary.json is missing")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn capability_flags_validate_loss_counters_and_dual_os_manifest() {
    // Malformed Linux perf loss counters do not enable has_loss_metadata.
    let perf_dir = tempfile::tempdir().unwrap();
    std::fs::write(perf_dir.path().join("stacks.folded"), "main;work 10\n").unwrap();
    std::fs::write(
        perf_dir.path().join("run.json"),
        r#"{"actual_backend":"linux_perf","profile_kind":"cpu","measurement":{"event":"cycles"}}"#,
    )
    .unwrap();
    std::fs::write(
        perf_dir.path().join("summary.json"),
        r#"{"profile":{"lost_records":null,"lost_samples":"0","dropped_samples":0}}"#,
    )
    .unwrap();
    let perf = analyze_input(perf_dir.path(), None).unwrap();
    assert!(!perf.capabilities.has_loss_metadata);
    assert_eq!(perf.capabilities.has_symbols, None);

    // Tokio task lane recognizes dropped_events: 0; stitched enables has_sched_waits.
    let dual_dir = tempfile::tempdir().unwrap();
    write_dual_async_fixture(dual_dir.path());
    std::fs::write(
        dual_dir.path().join("summary.json"),
        r#"{"dropped_events":0}"#,
    )
    .unwrap();
    std::fs::write(
        dual_dir.path().join("os_threads/run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "async",
            "measurement": { "weight_unit": "nanoseconds" },
            "requested_controls": { "symbols": false },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dual_dir.path().join("stacks.stitched.folded"),
        "worker;[task] a;poll 25\n",
    )
    .unwrap();

    let busy = analyze_input(dual_dir.path(), Some("tasks_busy")).unwrap();
    assert!(busy.capabilities.has_loss_metadata);
    let stitched = analyze_input(dual_dir.path(), Some("stitched_os_threads")).unwrap();
    assert!(stitched.capabilities.has_sched_waits);
    let os_threads = analyze_input(dual_dir.path(), Some("os_threads")).unwrap();
    assert_eq!(os_threads.capabilities.has_symbols, Some(false));
    assert!(os_threads.capabilities.has_sched_waits);
}

#[test]
fn exact_u64_ranking_beats_f64_rounding_above_2_pow_53() {
    let dir = tempfile::tempdir().unwrap();
    let folded_path = dir.path().join("big_rank.folded");
    std::fs::write(&folded_path, "a 9007199254740992\nz 9007199254740993\n").unwrap();

    let full = hotlap::run_cli([
        "hotlap",
        "analyze",
        folded_path.to_str().unwrap(),
        "--limit",
        "1",
        "--json",
    ])
    .unwrap();
    let full_json: Value = serde_json::from_str(&full.stdout).unwrap();
    assert_eq!(full_json["self_samples"][0]["name"], "z");
    assert_eq!(full_json["inclusive"][0]["name"], "z");

    let top = hotlap::run_cli([
        "hotlap",
        "analyze",
        folded_path.to_str().unwrap(),
        "top",
        "--limit",
        "1",
        "--json",
    ])
    .unwrap();
    let top_json: Value = serde_json::from_str(&top.stdout).unwrap();
    assert_eq!(top_json[0]["name"], "z");
}

#[test]
fn text_output_sanitizes_control_and_bidi_chars_and_shows_raw_depth() {
    let raw_name = "bad\x1b[31m\u{202e}x";
    let folded = format!("app;{raw_name};{raw_name} 100\n");
    let mut source = AnalysisSource::standalone_folded(Path::new("rec\nline.folded"));
    source.event_kind = "cpu\rinjected".to_owned();
    let analysis =
        analyze_folded_stacks(&folded, source, AnalysisCapabilities::standalone_folded()).unwrap();
    let json: Value =
        serde_json::from_str(&render_analysis_report(&analysis, true).unwrap()).unwrap();
    assert_eq!(json["self_samples"][0]["name"], raw_name);
    assert_eq!(json["source"]["path"], "rec\nline.folded");
    let text = render_analysis_report(&analysis, false).unwrap();
    assert!(!text.contains('\x1b'), "{text:?}");
    assert!(!text.contains('\u{202e}'), "{text:?}");
    assert!(!text.contains('\r'), "{text:?}");
    assert!(text.contains("rec line.folded"), "{text:?}");
    assert!(text.contains("event=cpu injected"), "{text:?}");
    assert!(text.contains("Raw-depth inclusive coverage"), "{text}");
    assert!(text.contains("200.00%"), "{text}");
    assert!(text.contains("Capabilities: symbols=unknown"), "{text}");

    // Legacy SVG leaves recursion unset and avoids claiming folded stacks were absent.
    let dir = tempfile::tempdir().unwrap();
    let svg_path = dir.path().join("legacy.svg");
    write_svg(&svg_path, &["app;work;work 100"]);
    let svg_report = analyze_input(&svg_path, None).unwrap();
    assert!(svg_report.recursion.is_none());
    assert!(
        svg_report
            .warnings
            .iter()
            .all(|w| !w.contains("were unavailable")),
        "{:?}",
        svg_report.warnings
    );
}

#[test]
fn round_two_quantity_dual_isolation_and_standalone_deannotate() {
    // 1. Dual os_threads never inherits root Tokio summary scope or manifest,
    //    and stitched_os_threads reads symbols from os_threads/run.json without Tokio loss flag.
    let dual_dir = tempfile::tempdir().unwrap();
    write_dual_async_fixture(dual_dir.path());
    std::fs::write(
        dual_dir.path().join("summary.json"),
        r#"{"scope":"tasks","dropped_events":0}"#,
    )
    .unwrap();
    std::fs::write(
        dual_dir.path().join("os_threads/run.json"),
        serde_json::json!({
            "actual_backend": "macos_xctrace",
            "profile_kind": "async",
            "measurement": { "weight_unit": "nanoseconds" },
            "requested_controls": { "symbols": false },
            "artifacts": ["stacks.folded"]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dual_dir.path().join("stacks.stitched.folded"),
        "worker;[task] a;poll 25\n",
    )
    .unwrap();
    let os_threads = analyze_input(dual_dir.path(), Some("os_threads")).unwrap();
    assert_eq!(os_threads.source.scope.as_deref(), Some("os_threads"));
    assert_eq!(os_threads.source.quantity, "off_cpu_wait");
    let stitched = analyze_input(dual_dir.path(), Some("stitched_os_threads")).unwrap();
    assert!(!stitched.capabilities.has_loss_metadata);
    assert_eq!(stitched.capabilities.has_symbols, Some(false));
    let sched = analyze_input(dual_dir.path(), Some("tasks_scheduled")).unwrap();
    assert_eq!(sched.source.quantity, "task_scheduled_wait");

    // When os_threads/run.json is absent too, do not borrow Tokio root metadata.
    std::fs::remove_file(dual_dir.path().join("os_threads/run.json")).unwrap();
    let os_missing = analyze_input(dual_dir.path(), Some("os_threads")).unwrap();
    assert_eq!(os_missing.source.scope.as_deref(), Some("os_threads"));
    assert_eq!(os_missing.source.unit, "unknown");
    assert!(!os_missing.capabilities.has_loss_metadata);

    // 2. Quantity alignment with capture schema: cycles -> cpu_cycles, default -> unknown,
    //    missing-summary xctrace cpu -> unknown.
    let perf_cycles = tempfile::tempdir().unwrap();
    std::fs::write(perf_cycles.path().join("stacks.folded"), "main;work 10\n").unwrap();
    std::fs::write(
        perf_cycles.path().join("run.json"),
        r#"{"actual_backend":"linux_perf","profile_kind":"cpu","measurement":{"event":"cycles"}}"#,
    )
    .unwrap();
    let pc = analyze_input(perf_cycles.path(), None).unwrap();
    assert_eq!(pc.source.quantity, "cpu_cycles");
    assert_eq!(pc.source.scope.as_deref(), Some("cpu"));

    // 3. Standalone .folded deannotates consistently with directory analysis,
    //    and bare annotation suffixes never normalize to "".
    let native_dir = tempfile::tempdir().unwrap();
    let folded_path = native_dir.path().join("stacks.folded");
    std::fs::write(&folded_path, "outer;inner_[i];_[i] 10\n").unwrap();
    let from_dir = analyze_input(native_dir.path(), None).unwrap();
    let from_file = analyze_input(&folded_path, None).unwrap();
    assert_eq!(from_dir.inclusive, from_file.inclusive);
    assert!(from_file.inclusive.iter().any(|e| e.name == "inner"));
    assert!(from_file.self_samples.iter().any(|e| e.name == "_[i]"));
    assert!(!from_file.inclusive.iter().any(|e| e.name.is_empty()));

    // 4. Error diagnostics sanitize control/bidi characters.
    let mut bad_a = AnalysisSource::standalone_folded(Path::new("a.folded"));
    let mut bad_b = AnalysisSource::standalone_folded(Path::new("b.folded"));
    bad_a.unit = "ns\x1b[31m".to_owned();
    bad_b.unit = "cycles\u{202e}".to_owned();
    let err = hotlap::analysis::validate_diff_compatibility(&bad_a, &bad_b).unwrap_err();
    assert!(!err.to_string().contains('\x1b'), "{err:?}");
    assert!(!err.to_string().contains('\u{202e}'), "{err:?}");

    // 5. Extensionless SVG sniff tolerates split multibyte UTF-8 at byte 512,
    //    and blank profile.weight_unit falls through to top-level weight_unit.
    let extless = native_dir.path().join("extensionless_svg");
    let mut bytes = b"<?xml version=\"1.0\"?><svg>".to_vec();
    bytes.resize(511, b' ');
    bytes.extend_from_slice(&[0xc3, 0xa9]); // 'é' split across 512-byte boundary
    std::fs::write(&extless, bytes).unwrap();
    assert!(matches!(
        hotlap::analysis::resolve_analysis_input(&extless, None).unwrap(),
        hotlap::analysis::ResolvedAnalysisInput::LegacySvg { .. }
    ));

    let blank_unit_dir = tempfile::tempdir().unwrap();
    std::fs::write(blank_unit_dir.path().join("stacks.folded"), "main;work 5\n").unwrap();
    std::fs::write(
        blank_unit_dir.path().join("run.json"),
        r#"{"actual_backend":"offcpu","profile_kind":"offcpu"}"#,
    )
    .unwrap();
    std::fs::write(
        blank_unit_dir.path().join("summary.json"),
        r#"{"profile":{"weight_unit":"   "},"weight_unit":"nanoseconds"}"#,
    )
    .unwrap();
    let blank_report = analyze_input(blank_unit_dir.path(), None).unwrap();
    assert_eq!(blank_report.source.unit, "nanoseconds");
}

#[test]
fn extensionless_svg_sniff_and_svg_only_summary_sidecar() {
    let native_dir = tempfile::tempdir().unwrap();
    // Extensionless folded file starting with `<svg::` stays folded, not SVG.
    let svg_symbol = native_dir.path().join("extensionless_folded");
    std::fs::write(&svg_symbol, "<svg::Node as core::fmt::Display>::fmt 1\n").unwrap();
    assert!(matches!(
        hotlap::analysis::resolve_analysis_input(&svg_symbol, None).unwrap(),
        hotlap::analysis::ResolvedAnalysisInput::FoldedStacks { .. }
    ));
    // Corrupt summary.json does not block SVG-only directory fallback.
    let svg_only_dir = tempfile::tempdir().unwrap();
    write_svg(
        &svg_only_dir.path().join("flamegraph.svg"),
        &["app;work 10"],
    );
    std::fs::write(svg_only_dir.path().join("summary.json"), "{broken json").unwrap();
    assert!(matches!(
        hotlap::analysis::resolve_analysis_input(svg_only_dir.path(), None).unwrap(),
        hotlap::analysis::ResolvedAnalysisInput::LegacySvg { .. }
    ));
}
