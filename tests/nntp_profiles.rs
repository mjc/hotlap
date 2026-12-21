//! Compact projections of the same NNTP captures used in the flame graph examples.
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

#[test]
fn cpu_stacks_retain_leaf_counts_below_the_saved_graphs_cutoff() {
    let cpu: Cpu = serde_json::from_str(&fixture("cpu.json")).unwrap();
    let mut stack = Vec::new();
    let mut folded = String::new();
    let mut leaves = BTreeMap::new();
    assert_eq!(cpu.rows.len(), 4_916);
    for (count, shared, suffix) in cpu.rows {
        assert!(shared <= stack.len());
        stack.truncate(shared);
        stack.extend(suffix.iter().map(|&id| cpu.symbols[id].as_str()));
        *leaves.entry(*stack.last().unwrap()).or_insert(0_u64) += count;
        writeln!(folded, "{} {count}", stack.join(";")).unwrap();
    }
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
