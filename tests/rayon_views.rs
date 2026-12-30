use std::path::Path;

use hotlap::analysis::{analyze_input, render_analysis_report, validate_diff_compatibility};
use hotlap::flamegraph::{BuiltinFlamegraphRenderer, FlamegraphRenderer, FlamegraphRequest};
use hotlap::summary::rayon_views::{
    LANE_RAYON_APPLICATION, LANE_RAYON_CRITICAL, LANE_RAYON_ITERATOR, LANE_RAYON_QUEUE,
    LANE_RAYON_SCHEDULER, LANE_RAYON_WORKERS, STACKS_RAYON_CRITICAL_FOLDED,
    STACKS_RAYON_QUEUE_FOLDED, STACKS_RAYON_WORKERS_FOLDED, build_rayon_flamegraph_lanes,
    format_worker_frame, parse_worker_frame, reconcile_cpu_folded, render_rayon_views_svg,
};

const MIXED_CPU_STACKS: &str = "\
rayon-0;rayon_core::registry::WorkerThread::wait_until_cold;rayon_core::sleep::Sleep::sleep;std::thread::park;__psynch_cvwait 400
rayon-1;rayon_core::join::join_context;rayon::slice::quicksort::recurse 150
rayon-1;rayon_core::registry::WorkerThread::execute;rayon_core::job::JobRef::execute;my_app::transform 350
main;my_app::startup 100
";

fn write_cpu_run(dir: &Path, stacks: &str, artifacts: &[&str]) {
    std::fs::write(dir.join("stacks.folded"), stacks).unwrap();
    std::fs::write(
        dir.join("run.json"),
        serde_json::json!({
            "profile_kind": "cpu",
            "actual_backend": "macos_xctrace",
            "requested_controls": { "symbols": true },
            "artifacts": artifacts,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("summary.json"),
        serde_json::json!({ "profile": { "weight_unit": "nanoseconds" } }).to_string(),
    )
    .unwrap();
}

#[test]
fn cpu_drilldown_lanes_partition_and_reconcile_mixed_workload() {
    let dir = tempfile::tempdir().unwrap();
    write_cpu_run(dir.path(), MIXED_CPU_STACKS, &["stacks.folded"]);

    let totals = reconcile_cpu_folded(MIXED_CPU_STACKS).unwrap();
    assert_eq!(totals.total, 1_000);
    assert_eq!(totals.scheduler, 400);
    assert_eq!(totals.iterator, 150);
    assert_eq!(totals.application, 350);
    assert_eq!(totals.non_rayon, 100);
    assert_eq!(
        totals.scheduler + totals.iterator + totals.application + totals.non_rayon,
        totals.total
    );

    let full = analyze_input(dir.path(), None).unwrap();
    assert_eq!(full.total_samples, 1_000);
    assert!(full.rayon.is_some());

    let scheduler = analyze_input(dir.path(), Some(LANE_RAYON_SCHEDULER)).unwrap();
    let iterator = analyze_input(dir.path(), Some(LANE_RAYON_ITERATOR)).unwrap();
    let application = analyze_input(dir.path(), Some(LANE_RAYON_APPLICATION)).unwrap();

    for (analysis, lane, expected) in [
        (&scheduler, LANE_RAYON_SCHEDULER, 400),
        (&iterator, LANE_RAYON_ITERATOR, 150),
        (&application, LANE_RAYON_APPLICATION, 350),
    ] {
        assert_eq!(analysis.source.lane.as_deref(), Some(lane));
        assert_eq!(analysis.source.scope.as_deref(), Some(lane));
        assert_eq!(analysis.source.unit, "nanoseconds");
        assert_eq!(analysis.source.quantity, "cpu_time");
        assert_eq!(analysis.total_samples, expected);
        assert!(analysis.rayon.is_none());
    }
    assert_eq!(
        scheduler.total_samples
            + iterator.total_samples
            + application.total_samples
            + totals.non_rayon,
        full.total_samples
    );
    assert!(validate_diff_compatibility(&scheduler.source, &application.source).is_err());

    let standalone = dir.path().join("stacks.folded");
    let standalone_sched = analyze_input(&standalone, Some(LANE_RAYON_SCHEDULER)).unwrap();
    assert_eq!(standalone_sched.total_samples, 400);
    assert!(analyze_input(&standalone, Some("tasks_busy")).is_err());
}

#[test]
fn explicit_worker_queue_and_critical_lanes_preserve_units_and_reject_unknown_ids() {
    let dir = tempfile::tempdir().unwrap();
    let worker_stacks = format!(
        "{};rayon_core::registry::main_loop;my_app::work 600\n\
         {};rayon_core::registry::main_loop;my_app::idle 200\n",
        format_worker_frame("tid:202").unwrap(),
        format_worker_frame("tid:203").unwrap(),
    );
    write_cpu_run(
        dir.path(),
        MIXED_CPU_STACKS,
        &["stacks.folded", STACKS_RAYON_WORKERS_FOLDED],
    );
    std::fs::write(dir.path().join(STACKS_RAYON_WORKERS_FOLDED), &worker_stacks).unwrap();

    // CPU profile with supplementary worker artifact still analyzes default os_threads.
    let default = analyze_input(dir.path(), None).unwrap();
    assert_eq!(default.source.lane, None);
    assert!(default.rayon.is_some());

    let workers = analyze_input(dir.path(), Some(LANE_RAYON_WORKERS)).unwrap();
    assert_eq!(workers.source.unit, "nanoseconds");
    assert_eq!(workers.source.quantity, "cpu_time");
    assert_eq!(workers.source.scope.as_deref(), Some(LANE_RAYON_WORKERS));
    assert_eq!(workers.total_samples, 800);
    assert!(workers.rayon.is_none());

    let worker_202 = analyze_input(dir.path(), Some("rayon_worker:tid:202")).unwrap();
    assert_eq!(worker_202.total_samples, 600);
    assert!(
        worker_202
            .self_samples
            .iter()
            .any(|entry| entry.name == "my_app::work")
    );
    assert!(
        !worker_202
            .inclusive
            .iter()
            .any(|entry| entry.name.starts_with("[worker] "))
    );

    let unknown = analyze_input(dir.path(), Some("rayon_worker:tid:999")).unwrap_err();
    let msg = unknown.to_string();
    assert!(msg.contains("unknown Rayon worker"), "{msg}");
    assert!(msg.contains("tid:202"), "{msg}");

    assert!(analyze_input(dir.path(), Some("rayon_worker:")).is_err());

    // Adding queue-delay and critical-path nanosecond artifacts requires explicit --lane.
    write_cpu_run(
        dir.path(),
        MIXED_CPU_STACKS,
        &[
            "stacks.folded",
            STACKS_RAYON_WORKERS_FOLDED,
            STACKS_RAYON_QUEUE_FOLDED,
            STACKS_RAYON_CRITICAL_FOLDED,
        ],
    );
    std::fs::write(
        dir.path().join(STACKS_RAYON_QUEUE_FOLDED),
        "pool%3Bimages;job%25wait 2500\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(STACKS_RAYON_CRITICAL_FOLDED),
        "pool%3Bimages;stage_a 9000\n",
    )
    .unwrap();

    assert!(analyze_input(dir.path(), None).is_err());

    let queue = analyze_input(dir.path(), Some(LANE_RAYON_QUEUE)).unwrap();
    assert_eq!(queue.source.unit, "nanoseconds");
    assert_eq!(queue.source.quantity, "rayon_queue_delay");
    assert_eq!(queue.source.count_basis, "duration");
    assert!(queue.capabilities.has_sched_waits);
    assert!(queue.inclusive.iter().any(|e| e.name == "pool;images"));
    assert!(queue.self_samples.iter().any(|e| e.name == "job%wait"));

    let critical = analyze_input(dir.path(), Some(LANE_RAYON_CRITICAL)).unwrap();
    assert_eq!(critical.source.unit, "nanoseconds");
    assert_eq!(critical.source.quantity, "rayon_critical_path");
    assert_eq!(critical.source.count_basis, "duration");
    assert!(!critical.capabilities.has_sched_waits);
    assert_eq!(critical.total_samples, 9_000);

    assert!(validate_diff_compatibility(&queue.source, &critical.source).is_err());
    assert!(validate_diff_compatibility(&workers.source, &queue.source).is_err());
}

#[test]
fn worker_escaping_and_malformed_rows_stay_safe() {
    let raw_id = "pool;1%<tag>\n\x1b[31m";
    let frame = format_worker_frame(raw_id).unwrap();
    assert!(!frame.contains('\n'));
    assert!(!frame.contains('\x1b'));
    assert!(!frame.contains(';'));
    assert_eq!(
        parse_worker_frame(&frame).as_deref(),
        Some("pool;1%<tag>  [31m")
    );
    assert!(format_worker_frame("   ").is_err());

    let dir = tempfile::tempdir().unwrap();
    write_cpu_run(
        dir.path(),
        MIXED_CPU_STACKS,
        &["stacks.folded", STACKS_RAYON_WORKERS_FOLDED],
    );
    std::fs::write(
        dir.path().join(STACKS_RAYON_WORKERS_FOLDED),
        format!("{frame};my_app::leaf%25raw 100\n"),
    )
    .unwrap();

    let workers = analyze_input(dir.path(), Some(LANE_RAYON_WORKERS)).unwrap();
    let text = render_analysis_report(&workers, false).unwrap();
    assert!(!text.contains('\x1b'));
    assert!(
        workers
            .inclusive
            .iter()
            .any(|entry| entry.name == "[worker] pool;1%<tag>  [31m")
    );
    assert!(
        workers
            .self_samples
            .iter()
            .any(|entry| entry.name == "my_app::leaf%25raw")
    );

    let selector = format!("rayon_worker:{}", parse_worker_frame(&frame).unwrap());
    let single = analyze_input(dir.path(), Some(&selector)).unwrap();
    assert_eq!(single.total_samples, 100);

    // Reject worker folded files missing direct [worker] frame prefixes.
    std::fs::write(
        dir.path().join(STACKS_RAYON_WORKERS_FOLDED),
        "rayon-0;my_app::work 100\n",
    )
    .unwrap();
    assert!(analyze_input(dir.path(), Some(LANE_RAYON_WORKERS)).is_err());
    assert!(analyze_input(dir.path(), Some("rayon_worker:rayon-0")).is_err());
}

#[test]
fn non_rayon_offcpu_and_legacy_svg_replay_stay_safe() {
    let non_rayon_dir = tempfile::tempdir().unwrap();
    write_cpu_run(
        non_rayon_dir.path(),
        "main;my_app::work 100\n",
        &["stacks.folded"],
    );
    assert!(analyze_input(non_rayon_dir.path(), Some(LANE_RAYON_SCHEDULER)).is_err());
    assert_eq!(
        build_rayon_flamegraph_lanes(non_rayon_dir.path())
            .unwrap()
            .len(),
        0
    );

    let offcpu_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        offcpu_dir.path().join("stacks.folded"),
        "rayon-0;rayon_core::sleep::Sleep::sleep;__psynch_cvwait 500\n",
    )
    .unwrap();
    std::fs::write(
        offcpu_dir.path().join("run.json"),
        serde_json::json!({
            "profile_kind": "offcpu",
            "actual_backend": "offcpu",
            "requested_controls": { "symbols": true },
            "artifacts": ["stacks.folded"],
        })
        .to_string(),
    )
    .unwrap();
    assert!(analyze_input(offcpu_dir.path(), Some(LANE_RAYON_SCHEDULER)).is_err());
    assert_eq!(
        build_rayon_flamegraph_lanes(offcpu_dir.path())
            .unwrap()
            .len(),
        0
    );

    let legacy_dir = tempfile::tempdir().unwrap();
    let svg_path = legacy_dir.path().join("flamegraph.svg");
    BuiltinFlamegraphRenderer
        .render(&FlamegraphRequest {
            title: "Legacy".to_owned(),
            folded_stacks: MIXED_CPU_STACKS.to_owned(),
            output: svg_path,
        })
        .unwrap();
    assert!(analyze_input(legacy_dir.path(), None).is_ok());
    assert!(analyze_input(legacy_dir.path(), Some(LANE_RAYON_SCHEDULER)).is_err());
}

#[test]
fn renders_rayon_views_through_builtin_multi_lane_renderer() {
    let dir = tempfile::tempdir().unwrap();
    write_cpu_run(
        dir.path(),
        MIXED_CPU_STACKS,
        &[
            "stacks.folded",
            STACKS_RAYON_WORKERS_FOLDED,
            STACKS_RAYON_QUEUE_FOLDED,
            STACKS_RAYON_CRITICAL_FOLDED,
        ],
    );
    let worker_frame = format_worker_frame("tid:1<script>&\"x").unwrap();
    std::fs::write(
        dir.path().join(STACKS_RAYON_WORKERS_FOLDED),
        format!("{worker_frame};rayon_core::registry::main_loop;my_app::work 500\n"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(STACKS_RAYON_QUEUE_FOLDED),
        "queue;job 1200\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(STACKS_RAYON_CRITICAL_FOLDED),
        "critical;stage 3400\n",
    )
    .unwrap();

    let out_svg = dir.path().join("rayon-views.svg");
    let rendered = render_rayon_views_svg(dir.path(), "Rayon <Views> & Co", &out_svg).unwrap();
    assert_eq!(
        rendered,
        vec![
            LANE_RAYON_SCHEDULER,
            LANE_RAYON_ITERATOR,
            LANE_RAYON_APPLICATION,
            LANE_RAYON_WORKERS,
            LANE_RAYON_QUEUE,
            LANE_RAYON_CRITICAL,
        ]
    );
    let svg = std::fs::read_to_string(&out_svg).unwrap();
    let doc = roxmltree::Document::parse_with_options(
        &svg,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .unwrap();
    let lane_ids: Vec<&str> = doc
        .descendants()
        .filter_map(|node| node.attribute("data-lane-id"))
        .collect();
    assert_eq!(lane_ids, rendered);
    assert!(svg.contains("Rayon &lt;Views&gt; &amp; Co"));
    assert!(svg.contains("&lt;script&gt;&amp;&quot;x"));
    assert!(!svg.contains("<script>"));
    assert!(svg.contains("nanoseconds"));
}

#[test]
fn rayon_lanes_are_reachable_via_cli() {
    let dir = tempfile::tempdir().unwrap();
    write_cpu_run(
        dir.path(),
        MIXED_CPU_STACKS,
        &[
            "stacks.folded",
            STACKS_RAYON_WORKERS_FOLDED,
            STACKS_RAYON_QUEUE_FOLDED,
            STACKS_RAYON_CRITICAL_FOLDED,
        ],
    );
    let workers = format!(
        "{};rayon_core::registry::main_loop;my_app::work 600\n\
         {};rayon_core::registry::main_loop;my_app::idle 200\n",
        format_worker_frame("pid:1/tid:202").unwrap(),
        format_worker_frame("pid:1/tid:203").unwrap(),
    );
    std::fs::write(dir.path().join(STACKS_RAYON_WORKERS_FOLDED), workers).unwrap();
    std::fs::write(
        dir.path().join(STACKS_RAYON_QUEUE_FOLDED),
        "pool%3Bimages;job%25wait 2500\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(STACKS_RAYON_CRITICAL_FOLDED),
        "pool%3Bimages;stage_a 9000\n",
    )
    .unwrap();

    let root = dir.path().to_str().unwrap();
    for (lane, expected_total, expected_unit, expected_quantity) in [
        (LANE_RAYON_SCHEDULER, 400, "nanoseconds", "cpu_time"),
        (LANE_RAYON_ITERATOR, 150, "nanoseconds", "cpu_time"),
        (LANE_RAYON_APPLICATION, 350, "nanoseconds", "cpu_time"),
        (LANE_RAYON_WORKERS, 800, "nanoseconds", "cpu_time"),
        ("rayon_worker:pid:1/tid:202", 600, "nanoseconds", "cpu_time"),
        (LANE_RAYON_QUEUE, 2_500, "nanoseconds", "rayon_queue_delay"),
        (
            LANE_RAYON_CRITICAL,
            9_000,
            "nanoseconds",
            "rayon_critical_path",
        ),
    ] {
        let output =
            hotlap::run_cli(["hotlap", "analyze", root, "--lane", lane, "--json"]).unwrap();
        assert_eq!(output.exit_code, 0, "lane={lane} stderr={}", output.stderr);
        let report: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(report["source"]["lane"], lane);
        assert_eq!(report["source"]["unit"], expected_unit);
        assert_eq!(report["source"]["quantity"], expected_quantity);
        assert_eq!(report["total_samples"], expected_total);
        assert!(report.get("rayon").is_none());
    }

    let callers = hotlap::run_cli([
        "hotlap",
        "analyze",
        root,
        "--lane",
        "rayon_worker:pid:1/tid:202",
        "callers",
        "my_app::work",
        "--json",
    ])
    .unwrap();
    assert_eq!(callers.exit_code, 0, "stderr={}", callers.stderr);
    let callers_json: serde_json::Value = serde_json::from_str(&callers.stdout).unwrap();
    assert_eq!(callers_json["matched_samples"], 600);

    assert!(
        hotlap::run_cli([
            "hotlap",
            "analyze",
            root,
            "--lane",
            "rayon_worker:pid:1/tid:999"
        ])
        .is_err()
    );
    assert!(hotlap::run_cli(["hotlap", "analyze", root, "--lane", "rayon_worker:"]).is_err());
}
