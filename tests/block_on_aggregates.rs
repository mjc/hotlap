//! Aggregate `scheduled_ns` accounting that keeps unreliable `block_on` root
//! time separate from executor queue delay.

use std::collections::BTreeMap;

use hotlap::backends::async_runtime::{
    ASYNC_TASKS_SCOPE, ASYNC_TASKS_SCOPE_NOTE, AsyncRuntimeKind, AsyncTaskEntry, AsyncTaskState,
    AsyncTaskSummary,
};

fn summary(tasks: Vec<AsyncTaskEntry>) -> AsyncTaskSummary {
    AsyncTaskSummary {
        runtime: AsyncRuntimeKind::Tokio,
        source: "console_subscriber".to_owned(),
        scope: ASYNC_TASKS_SCOPE.to_owned(),
        unit: "nanoseconds".to_owned(),
        scope_note: ASYNC_TASKS_SCOPE_NOTE.to_owned(),
        endpoint: None,
        capture_window_ms: Some(1_000),
        updates_received: 1,
        dropped_events: 0,
        total_tasks_observed: 0,
        active_tasks: 0,
        completed_tasks: 0,
        tasks,
        resources: Vec::new(),
        warnings: Vec::new(),
        diagnostics: Vec::new(),
        extra: BTreeMap::new(),
    }
}

fn block_on_task(id: u64, scheduled_ns: u64) -> AsyncTaskEntry {
    let mut fields = BTreeMap::new();
    fields.insert("kind".to_owned(), "block_on".to_owned());
    AsyncTaskEntry {
        id,
        state: AsyncTaskState::Idle,
        scheduled_ns,
        wakes: 0,
        fields,
        ..AsyncTaskEntry::default()
    }
}

fn woken_task(id: u64, scheduled_ns: u64) -> AsyncTaskEntry {
    AsyncTaskEntry {
        id,
        state: AsyncTaskState::Running,
        scheduled_ns,
        wakes: 3,
        ..AsyncTaskEntry::default()
    }
}

fn folded_scheduled_sum(summary: &AsyncTaskSummary) -> u64 {
    summary
        .folded_scheduled_stacks()
        .lines()
        .map(|line| {
            line.rsplit_once(' ')
                .expect("folded line ends with a weight")
                .1
                .parse::<u64>()
                .expect("folded weight is a u64")
        })
        .sum()
}

#[test]
fn mixed_block_on_root_is_separated_from_reliable_scheduled_time() {
    let root_scheduled = 9_000_000_000_u64;
    let mut summary = summary(vec![
        block_on_task(1, root_scheduled),
        woken_task(2, 1_500),
        woken_task(3, 2_500),
    ]);
    summary.finalize();

    let aggregates = summary.scheduled_aggregates();
    assert_eq!(aggregates.reliable_scheduled_ns, Some(4_000));
    assert_eq!(aggregates.unreliable_scheduled_tasks, 1);
    assert_eq!(aggregates.unreliable_scheduled_ns, Some(root_scheduled));
    assert_eq!(
        aggregates.reliable_scheduled_ns,
        Some(folded_scheduled_sum(&summary))
    );

    // Raw per-task counters stay untouched.
    let root = summary
        .tasks
        .iter()
        .find(|task| task.id == 1)
        .expect("block_on root is retained");
    assert_eq!(root.scheduled_ns, root_scheduled);

    assert_eq!(summary.extra["reliable_scheduled_ns"], 4_000_u64);
    assert_eq!(summary.extra["unreliable_scheduled_tasks"], 1_u64);
    assert_eq!(summary.extra["unreliable_scheduled_ns"], root_scheduled);

    let text = summary.text();
    assert!(text.contains("1 task(s) excluded as unreliable"));
    assert!(text.contains("reliable scheduled total: 4000ns"));
}

#[test]
fn all_unreliable_population_has_no_reliable_total() {
    let mut summary = summary(vec![block_on_task(1, 10), block_on_task(2, 20)]);
    summary.finalize();

    let aggregates = summary.scheduled_aggregates();
    assert_eq!(aggregates.reliable_scheduled_ns, None);
    assert_eq!(aggregates.unreliable_scheduled_tasks, summary.tasks.len());
    assert_eq!(aggregates.unreliable_scheduled_ns, Some(30));
    assert!(!summary.extra.contains_key("reliable_scheduled_ns"));
}

#[test]
fn normal_population_reports_no_unreliable_tasks() {
    let mut summary = summary(vec![woken_task(1, 700), woken_task(2, 300)]);
    summary.finalize();

    let aggregates = summary.scheduled_aggregates();
    assert_eq!(aggregates.reliable_scheduled_ns, Some(1_000));
    assert_eq!(aggregates.unreliable_scheduled_tasks, 0);
    assert_eq!(aggregates.unreliable_scheduled_ns, None);
    assert!(!summary.extra.contains_key("unreliable_scheduled_tasks"));
    assert!(!summary.extra.contains_key("unreliable_scheduled_ns"));
}

#[test]
fn checked_overflow_yields_none_instead_of_wrapping() {
    let mut reliable = summary(vec![woken_task(1, u64::MAX), woken_task(2, 1)]);
    reliable.finalize();
    let aggregates = reliable.scheduled_aggregates();
    assert_eq!(aggregates.reliable_scheduled_ns, None);
    assert_eq!(aggregates.unreliable_scheduled_tasks, 0);

    let mut unreliable = summary(vec![block_on_task(3, u64::MAX), block_on_task(4, 1)]);
    unreliable.finalize();
    let aggregates = unreliable.scheduled_aggregates();
    assert_eq!(aggregates.reliable_scheduled_ns, None);
    assert_eq!(aggregates.unreliable_scheduled_tasks, 2);
    assert_eq!(aggregates.unreliable_scheduled_ns, None);
}

#[test]
fn legacy_summary_fixture_still_deserializes() {
    let raw = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nntp/before.json"),
    )
    .expect("before.json fixture is readable");
    let mut summary: AsyncTaskSummary =
        serde_json::from_str(&raw).expect("legacy summary deserializes");
    summary.finalize();

    let raw_total = summary
        .tasks
        .iter()
        .try_fold(0_u64, |sum, task| sum.checked_add(task.scheduled_ns))
        .expect("fixture scheduled_ns fits in u64");
    let aggregates = summary.scheduled_aggregates();
    assert_eq!(aggregates.unreliable_scheduled_tasks, 0);
    assert_eq!(aggregates.unreliable_scheduled_ns, None);
    assert_eq!(aggregates.reliable_scheduled_ns, Some(raw_total));
    assert_eq!(folded_scheduled_sum(&summary), raw_total);
}
