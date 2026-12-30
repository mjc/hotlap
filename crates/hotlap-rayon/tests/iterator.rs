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

#[test]
fn producer_with_max_len_emits_split_worker_and_preserves_order() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "producer");

    let values = pool.install(|| {
        jobs.profile("doubled", (0_u32..1024).into_par_iter().with_max_len(128))
            .map(|n| n * 2)
            .collect::<Vec<_>>()
    });
    assert_eq!(values.len(), 1024);
    assert_eq!(values[0], 0);
    assert_eq!(values[511], 1022);
    assert_eq!(values[1023], 2046);
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    let partitions: Vec<_> = log
        .iter()
        .filter(|event| event["kind"] == "partition")
        .collect();
    assert!(partitions.len() >= 8);
    assert_eq!(
        partitions
            .iter()
            .map(|e| e["items"].as_u64().unwrap())
            .sum::<u64>(),
        1024
    );
    assert!(
        partitions
            .iter()
            .all(|e| e["worker"].as_u64().is_some_and(|w| w < 2))
    );
    assert!(
        partitions
            .iter()
            .filter(|e| e["depth"].as_u64().is_some_and(|d| d > 0))
            .all(|e| e["split_worker"].as_u64().is_some_and(|w| w < 2))
    );
}

#[test]
fn unindexed_split_records_split_worker_on_both_branches_and_reductions() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "unindexed");

    let iter = rayon::iter::split(0_u64..1024, |range| {
        let len = range.end - range.start;
        if len <= 64 {
            (range, None)
        } else {
            let mid = range.start + len / 2;
            (range.start..mid, Some(mid..range.end))
        }
    });
    let total = pool.install(|| {
        jobs.profile("chunks", iter)
            .map(|range| range.end - range.start)
            .sum::<u64>()
    });
    assert_eq!(total, 1024);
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
    assert!(partitions.len() > 1);
    assert_eq!(reductions.len() + 1, partitions.len());
    assert!(
        partitions
            .iter()
            .all(|e| e["split_worker"].as_u64().is_some_and(|w| w < 2))
    );
    assert!(
        reductions
            .iter()
            .all(|e| e["split_worker"].as_u64().is_some_and(|w| w < 2))
    );
}

#[test]
fn tiny_and_empty_iterators_preserve_results_and_omit_split_worker() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "tiny");

    let empty = pool.install(|| {
        jobs.profile("empty", (0_u32..0).into_par_iter())
            .collect::<Vec<_>>()
    });
    let single = pool.install(|| {
        jobs.profile("single", (42_u32..43).into_par_iter())
            .collect::<Vec<_>>()
    });
    assert_eq!(empty, [] as [u32; 0]);
    assert_eq!(single, vec![42]);
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    let single_parts: Vec<_> = log
        .iter()
        .filter(|e| e["kind"] == "partition" && e["label"] == "single")
        .collect();
    assert_eq!(single_parts.len(), 1);
    assert_eq!(single_parts[0]["items"].as_u64(), Some(1));
    assert_eq!(single_parts[0]["depth"].as_u64(), Some(0));
    assert!(single_parts[0]["parent"].is_null());
    assert!(single_parts[0].get("split_worker").is_none());
    assert!(single_parts[0]["worker"].as_u64().is_some_and(|w| w < 2));

    let empty_parts: Vec<_> = log
        .iter()
        .filter(|e| e["kind"] == "partition" && e["label"] == "empty")
        .collect();
    assert_eq!(
        empty_parts
            .iter()
            .map(|e| e["items"].as_u64().unwrap())
            .sum::<u64>(),
        0
    );
    assert!(empty_parts.iter().all(|e| e.get("split_worker").is_none()));
}

#[test]
fn balanced_and_uneven_partitions_record_item_spread() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "spread");

    let balanced = pool.install(|| {
        jobs.profile(
            "balanced",
            (0_usize..1024)
                .into_par_iter()
                .with_min_len(256)
                .with_max_len(256),
        )
        .sum::<usize>()
    });
    let uneven = pool.install(|| {
        jobs.profile(
            "uneven",
            (0_usize..1024)
                .into_par_iter()
                .with_max_len(128)
                .filter(|&n| n < 128),
        )
        .sum::<usize>()
    });
    assert_eq!(balanced, 523_776);
    assert_eq!(uneven, 8_128);
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    let balanced_items: Vec<_> = log
        .iter()
        .filter(|e| e["kind"] == "partition" && e["label"] == "balanced")
        .map(|e| e["items"].as_u64().unwrap())
        .collect();
    assert_eq!(balanced_items, vec![256, 256, 256, 256]);

    let uneven_items: Vec<_> = log
        .iter()
        .filter(|e| e["kind"] == "partition" && e["label"] == "uneven")
        .map(|e| e["items"].as_u64().unwrap())
        .collect();
    assert!(uneven_items.len() >= 2);
    assert_eq!(uneven_items.iter().sum::<u64>(), 128);
    assert_eq!(uneven_items.iter().copied().min(), Some(0));
    assert!(uneven_items.iter().copied().max().unwrap() > 0);
}

#[test]
fn short_circuit_find_preserves_result_and_partition_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("rayon.jsonl");
    let events = Arc::new(EventLog::to_path(&log_path).unwrap());
    let recorder = RayonRecorder::default().with_events(Arc::clone(&events));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "short-circuit");

    let found_any = pool.install(|| {
        jobs.profile("find-any", (0_u64..100_000).into_par_iter())
            .find_any(|&n| n == 1)
    });
    let found_first = pool.install(|| {
        jobs.profile(
            "find-first",
            (0_u64..1024).into_par_iter().filter(|n| n % 2 == 0),
        )
        .find_first(|&n| n >= 10)
    });
    assert_eq!(found_any, Some(1));
    assert_eq!(found_first, Some(10));
    jobs.finish().unwrap();

    let log = read_events(&log_path);
    let any_items: u64 = log
        .iter()
        .filter(|e| e["kind"] == "partition" && e["label"] == "find-any")
        .map(|e| e["items"].as_u64().unwrap())
        .sum();
    assert!((1..=100_000).contains(&any_items));

    let first_items: u64 = log
        .iter()
        .filter(|e| e["kind"] == "partition" && e["label"] == "find-first")
        .map(|e| e["items"].as_u64().unwrap())
        .sum();
    assert!((1..=512).contains(&first_items));
}

#[test]
fn disabled_recorder_preserves_iterator_outputs() {
    let recorder = RayonRecorder::default();
    assert!(!recorder.enabled());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = recorder.pool(&pool, "disabled");

    let collected = pool.install(|| {
        jobs.profile("map", (0_u32..512).into_par_iter().with_max_len(64))
            .map(|n| n + 1)
            .collect::<Vec<_>>()
    });
    let filtered = pool.install(|| {
        jobs.profile(
            "filter",
            (0_u64..1024).into_par_iter().filter(|n| n % 2 == 0),
        )
        .sum::<u64>()
    });
    let found = pool.install(|| {
        jobs.profile("find", (0_u64..1024).into_par_iter())
            .find_any(|&n| n == 77)
    });
    assert_eq!(collected.first(), Some(&1));
    assert_eq!(collected.last(), Some(&512));
    assert_eq!(filtered, 261_632);
    assert_eq!(found, Some(77));
    jobs.finish().unwrap();
}
