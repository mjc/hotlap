//! Compact projections of the same NNTP captures used in the flame graph examples.
use hotlap::analysis::{
    AnalysisCapabilities, AnalysisSource, AnalysisSourceKind, analyze_folded_stacks,
};
use hotlap::backends::async_runtime::AsyncTaskSummary;
use hotlap::flamegraph::analysis::parse_flamegraph;
use hotlap::flamegraph::render::{RenderOptions, render_flamegraph_from_str};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt::Write;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/nntp")
            .join(name),
    )
    .unwrap()
}

fn weights(folded: &str) -> Vec<u64> {
    let mut values: Vec<_> = folded
        .lines()
        .map(|line| line.rsplit_once(' ').unwrap().1.parse().unwrap())
        .collect();
    values.sort_unstable();
    values
}

#[test]
fn clients_at_one_spawn_site_keep_distinct_busy_and_scheduled_weights() {
    for (file, busy_ns, scheduled_ns, top_quarter_ns, starved, long_polls) in [
        (
            "before.json",
            9_884_071_019,
            28_322_667_245,
            9_105_639_162,
            48,
            488,
        ),
        (
            "fairness.json",
            5_032_638_650,
            1_804_207_155,
            1_390_818_657,
            0,
            2,
        ),
        (
            "wakeup.json",
            5_826_202_567,
            540_313_514,
            1_581_949_900,
            0,
            4,
        ),
    ] {
        let mut summary: AsyncTaskSummary = serde_json::from_str(&fixture(file)).unwrap();
        summary.finalize();
        assert_eq!(summary.completed_tasks, 64);
        let site = summary.tasks[0].spawn_location.as_ref().unwrap();
        assert!(
            summary
                .tasks
                .iter()
                .all(|t| t.spawn_location.as_ref() == Some(site))
        );
        let ids: std::collections::BTreeSet<_> = summary.tasks.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), 64);
        assert_eq!(summary.dropped_events, 0);
        let busy = weights(&summary.folded_busy_stacks());
        let scheduled = weights(&summary.folded_scheduled_stacks());
        assert_eq!((busy.len(), scheduled.len()), (64, 64));
        assert_eq!(busy.iter().sum::<u64>(), busy_ns);
        assert_eq!(scheduled.iter().sum::<u64>(), scheduled_ns);
        assert_eq!(busy[48..].iter().sum::<u64>(), top_quarter_ns);
        // Fixture-specific cross-check, not a general starvation threshold.
        let delayed = summary
            .tasks
            .iter()
            .filter(|task| task.scheduled_ns >= 500_000_000 && task.busy_ns < 20_000_000)
            .count();
        assert_eq!(delayed, starved);
        assert_eq!(
            summary.extra["all_stitched_polls"]["at_least_5ms"],
            long_polls
        );
    }
}

#[derive(Deserialize)]
struct Cpu {
    symbols: Vec<String>,
    // Sample count, number of frames shared with the previous row, suffix IDs.
    rows: Vec<(u64, usize, Vec<usize>)>,
}

fn expand_cpu_fixture() -> (String, BTreeMap<String, u64>) {
    let cpu: Cpu = serde_json::from_str(&fixture("cpu.json")).unwrap();
    let mut stack = Vec::new();
    let mut folded = String::new();
    let mut leaves = BTreeMap::new();
    assert_eq!(cpu.rows.len(), 4_916);
    for (count, shared, suffix) in cpu.rows {
        assert!(shared <= stack.len());
        stack.truncate(shared);
        stack.extend(suffix.iter().map(|&id| cpu.symbols[id].as_str()));
        *leaves
            .entry((*stack.last().unwrap()).to_owned())
            .or_insert(0_u64) += count;
        writeln!(folded, "{} {count}", stack.join(";")).unwrap();
    }
    (folded, leaves)
}

#[test]
fn cpu_stacks_retain_leaf_counts_below_the_saved_graphs_cutoff() {
    let (folded, leaves) = expand_cpu_fixture();
    assert_eq!(leaves.len(), 496);
    assert_eq!(leaves["_copy_to_iter"], 2_270);
    assert_eq!(leaves["nf_hook_slow"], 69);
    let options = RenderOptions {
        min_width: 0.0,
        ..RenderOptions::default()
    };
    let mut svg = Vec::new();
    render_flamegraph_from_str(&options, &folded, &mut svg).unwrap();
    let profile = parse_flamegraph(std::str::from_utf8(&svg).unwrap()).unwrap();
    assert_eq!(profile.total_samples, 16_027);
    assert_eq!(profile.self_samples.len(), leaves.len());
    for entry in profile.self_samples {
        assert_eq!(entry.samples, leaves[entry.name.as_str()], "{}", entry.name);
    }
}

#[test]
fn analyze_cpu_folded_stacks_directly_skips_svg_and_pruning() {
    let (folded, leaves) = expand_cpu_fixture();
    let source = AnalysisSource {
        kind: AnalysisSourceKind::FoldedStacks,
        path: "cpu.folded".to_owned(),
        lane: None,
        scope: None,
        quantity: "sample_count".to_owned(),
        unit: "samples".to_owned(),
        count_basis: "samples".to_owned(),
        event_kind: "cpu".to_owned(),
    };
    let analysis =
        analyze_folded_stacks(&folded, source, AnalysisCapabilities::standalone_folded()).unwrap();
    assert!(!analysis.capabilities.is_legacy_svg_import);
    assert_eq!(analysis.source.kind, AnalysisSourceKind::FoldedStacks);
    assert_eq!(analysis.source.unit, "samples");
    assert_eq!(analysis.total_samples, 16_027);
    assert_eq!(analysis.self_samples.len(), leaves.len());
    assert_eq!(
        analysis
            .self_samples
            .iter()
            .map(|entry| entry.samples)
            .sum::<u64>(),
        16_027
    );
    for entry in &analysis.self_samples {
        assert_eq!(entry.samples, leaves[entry.name.as_str()], "{}", entry.name);
    }
    assert_eq!(
        analysis
            .self_samples
            .iter()
            .find(|entry| entry.name == "_copy_to_iter")
            .unwrap()
            .samples,
        2_270
    );
    assert_eq!(
        analysis
            .self_samples
            .iter()
            .find(|entry| entry.name == "nf_hook_slow")
            .unwrap()
            .samples,
        69
    );

    // Verify direct analysis of the folded CPU stacks matches all 496 leaf symbols.
    let dir = tempfile::tempdir().unwrap();
    let folded_path = dir.path().join("stacks.folded");
    std::fs::write(&folded_path, &folded).unwrap();
    std::fs::write(dir.path().join("flamegraph.svg"), "NOT VALID SVG").unwrap();
    assert_cpu_cli_matches_unpruned(&folded_path);
    assert_cpu_cli_matches_unpruned(dir.path());
}

fn assert_cpu_cli_matches_unpruned(input: &std::path::Path) {
    let json_out = hotlap::run_cli([
        "hotlap",
        "analyze",
        input.to_str().unwrap(),
        "--min-percent",
        "0",
        "--limit",
        "1000",
        "--json",
    ])
    .unwrap();
    let report: serde_json::Value = serde_json::from_str(&json_out.stdout).unwrap();
    assert_eq!(report["source"]["kind"], "folded_stacks");
    assert_eq!(report["capabilities"]["is_legacy_svg_import"], false);
    assert_eq!(report["total_samples"], 16_027);
    let self_rows = report["self_samples"].as_array().unwrap();
    assert_eq!(self_rows.len(), 496);
    assert_eq!(
        self_rows
            .iter()
            .find(|row| row["name"] == "_copy_to_iter")
            .unwrap()["samples"],
        2_270
    );
    assert_eq!(
        self_rows
            .iter()
            .find(|row| row["name"] == "nf_hook_slow")
            .unwrap()["samples"],
        69
    );

    let text_out = hotlap::run_cli([
        "hotlap",
        "analyze",
        input.to_str().unwrap(),
        "--min-percent",
        "0",
        "--limit",
        "1000",
    ])
    .unwrap();
    assert!(text_out.stderr.is_empty(), "{}", text_out.stderr);
    assert!(
        text_out.stdout.starts_with("16027 units"),
        "{}",
        text_out.stdout
    );
    assert!(text_out.stdout.contains("Source: folded_stacks"));
    assert!(text_out.stdout.contains("Self coverage (exact leaf frame)"));
    assert!(text_out.stdout.contains("2270  _copy_to_iter"));
    assert!(text_out.stdout.contains("69  nf_hook_slow"));
}

#[test]
fn run_dir_with_pruned_svg_still_preserves_nf_hook_slow_from_source_stacks() {
    let (folded, _) = expand_cpu_fixture();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stacks.folded"), &folded).unwrap();
    let pruned_svg_path = dir.path().join("flamegraph.svg");
    let pruned_options = RenderOptions {
        min_width: 1.0,
        ..RenderOptions::default()
    };
    let mut pruned_svg = Vec::new();
    render_flamegraph_from_str(&pruned_options, &folded, &mut pruned_svg).unwrap();
    std::fs::write(&pruned_svg_path, &pruned_svg).unwrap();

    let svg_out = hotlap::run_cli([
        "hotlap",
        "analyze",
        pruned_svg_path.to_str().unwrap(),
        "--min-percent",
        "0",
        "--limit",
        "1000",
        "--json",
    ])
    .unwrap();
    let svg_report: serde_json::Value = serde_json::from_str(&svg_out.stdout).unwrap();
    assert_eq!(svg_report["source"]["kind"], "legacy_svg");
    assert_eq!(svg_report["capabilities"]["is_legacy_svg_import"], true);
    let warnings = svg_report["warnings"].as_array().unwrap();
    assert_ne!(warnings, &[] as &[serde_json::Value]);
    assert!(
        !svg_report["self_samples"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "nf_hook_slow"),
        "expected min_width=1.0 SVG to prune nf_hook_slow (0.43%)"
    );

    let dir_out = hotlap::run_cli([
        "hotlap",
        "analyze",
        dir.path().to_str().unwrap(),
        "--min-percent",
        "0",
        "--limit",
        "1000",
        "--json",
    ])
    .unwrap();
    let dir_report: serde_json::Value = serde_json::from_str(&dir_out.stdout).unwrap();
    assert_eq!(dir_report["source"]["kind"], "folded_stacks");
    assert_eq!(dir_report["total_samples"], 16_027);
    assert_eq!(
        dir_report["self_samples"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "nf_hook_slow")
            .unwrap()["samples"],
        69
    );
}
