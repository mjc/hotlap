use hotlap_rayon::{EventLog, RayonRecorder};
use rayon::prelude::*;
use serde_json::Value;
use std::sync::Arc;

fn read_events(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn indexed_profile_preserves_length_and_collection_order() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "iterator");
    let profiled = jobs.profile("squares", (0_u32..2048).into_par_iter().map(|n| n * n));

    assert_eq!(profiled.len(), 2048);
    let values = pool.install(|| profiled.collect::<Vec<_>>());
    assert_eq!(values.len(), 2048);
    assert_eq!(values[0], 0);
    assert_eq!(values[1], 1);
    assert_eq!(values[2047], 2047 * 2047);

    events.flush().unwrap();
    let log = read_events(&log_path);
    let partitions: Vec<_> = log
        .iter()
        .filter(|event| event["kind"] == "partition")
        .collect();
    assert_eq!(
        partitions
            .iter()
            .map(|e| e["items"].as_u64().unwrap())
            .sum::<u64>(),
        2048
    );
    assert!(partitions.iter().all(|event| event["label"] == "squares"));
    assert!(
        partitions
            .iter()
            .all(|event| event["items"].as_u64().is_some())
    );
    assert!(
        partitions
            .iter()
            .all(|event| event["duration_ns"].as_u64().is_some())
    );
    assert!(
        partitions
            .iter()
            .all(|event| event["depth"].as_u64().is_some())
    );
    assert!(
        partitions
            .iter()
            .any(|event| event["parent"].as_u64().is_some())
    );
}

#[test]
fn unindexed_profile_preserves_filter_and_reduce_results() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "iterator");
    let sum = pool.install(|| {
        jobs.profile(
            "odd-values",
            (0_u64..10_000).into_par_iter().filter(|n| n % 2 == 1),
        )
        .map(|n| n * 2)
        .sum::<u64>()
    });
    assert_eq!(sum, 50_000_000);
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    let partitions: Vec<_> = log
        .iter()
        .filter(|event| event["kind"] == "partition")
        .collect();
    let reductions: Vec<_> = log
        .iter()
        .filter(|event| event["kind"] == "reduce")
        .collect();
    assert_eq!(
        partitions
            .iter()
            .map(|e| e["items"].as_u64().unwrap())
            .sum::<u64>(),
        5000
    );
    assert_eq!(reductions.len() + 1, partitions.len());
    assert!(
        partitions
            .iter()
            .all(|event| event["label"] == "odd-values")
    );
    assert!(
        reductions
            .iter()
            .all(|event| event["label"] == "odd-values")
    );
    assert!(
        reductions
            .iter()
            .all(|event| event["duration_ns"].as_u64().is_some())
    );
    assert!(
        reductions
            .iter()
            .all(|event| event["id"].as_u64().is_some())
    );
}

#[test]
fn profile_executed_on_another_pool_does_not_record_that_pool_as_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let registered_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let other_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&registered_pool, "registered");
    let profiled = jobs.profile("wrong-pool", (0_u64..1000).into_par_iter());

    let sum = other_pool.install(|| profiled.sum::<u64>());
    assert_eq!(sum, 499_500);
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    assert!(
        log.iter()
            .all(|event| { event["kind"] != "partition" && event["kind"] != "reduce" })
    );
}

#[test]
fn profile_executed_by_main_caller_forwards_without_worker_attribution() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "registered");

    let values = jobs
        .profile("main-caller", (0_u32..128).into_par_iter().map(|n| n + 1))
        .collect::<Vec<_>>();
    assert_eq!(values.first(), Some(&1));
    assert_eq!(values.last(), Some(&128));
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    assert!(
        log.iter()
            .all(|event| { event["kind"] != "partition" && event["kind"] != "reduce" })
    );
}

#[test]
fn global_pool_profiles_partitions_when_driven_from_main() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events");
    let recorder =
        RayonRecorder::default().with_events(Arc::new(EventLog::to_path(&path).unwrap()));
    let jobs = recorder.current_pool("global");
    assert_eq!(
        jobs.profile("sum", (0..1024_u32).into_par_iter())
            .sum::<u32>(),
        523_776
    );
    jobs.finish().unwrap();
    let count: u64 = read_events(&path)
        .iter()
        .filter_map(|event| event["items"].as_u64())
        .sum();
    assert_eq!(count, 1024);
}
