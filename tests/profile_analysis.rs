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
    assert_eq!(a.recursion.recursive_entries, 1);
    assert_eq!(a.recursion.recursive_symbols, 1);
    assert_eq!(a.recursion.max_depth, Some(4));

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
        assert!(!err.to_string().is_empty());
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
    assert!(xctrace.warnings.is_empty());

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
    assert!(!perf.capabilities.has_symbols);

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
