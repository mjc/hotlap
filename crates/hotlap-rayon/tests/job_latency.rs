use hotlap_rayon::{EventLog, RayonRecorder, TaskStitchRecorder};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, mpsc},
    time::Duration,
};

fn read_events(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn single_pool() -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
}

fn jobs_for<'a>(events: &'a [Value], label: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e["kind"] == "job" && e["label"] == label)
        .collect()
}

fn assert_monotonic(event: &Value, expect_submit: bool) {
    let start_ns = event["start_ns"].as_u64().unwrap();
    let end_ns = event["end_ns"].as_u64().unwrap();
    let duration_ns = event["duration_ns"].as_u64().unwrap();
    assert!(start_ns <= end_ns, "start_ns > end_ns: {event}");
    assert_eq!(duration_ns, end_ns - start_ns, "{event}");
    if expect_submit {
        let submit_ns = event["submit_ns"].as_u64().unwrap();
        let queue_ns = event["queue_ns"].as_u64().unwrap();
        assert!(submit_ns <= start_ns, "submit_ns > start_ns: {event}");
        assert_eq!(queue_ns, start_ns - submit_ns, "{event}");
    } else {
        assert!(event.get("submit_ns").is_none(), "{event}");
        assert!(event.get("queue_ns").is_none(), "{event}");
    }
}

#[test]
fn blocked_single_worker_measures_queue_delay_for_enqueues_only() {
    let dir = tempfile::tempdir().unwrap();
    let events_path = dir.path().join("latency.jsonl");
    let jobs = Arc::new(
        RayonRecorder::default()
            .with_events(Arc::new(EventLog::to_path(&events_path).unwrap()))
            .build_pool("single", 1)
            .unwrap(),
    );

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let inner_jobs = Arc::clone(&jobs);
    let inner_done = done_tx.clone();
    jobs.spawn("blocker", move || {
        started_tx.send(()).unwrap();
        let value = inner_jobs.install("inner_install", || 7);
        assert_eq!(value, 7);
        inner_jobs.spawn("inner_spawn", move || {
            inner_done.send("inner_spawn").unwrap();
        });
        release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let ext_spawn_done = done_tx.clone();
    jobs.spawn("ext_spawn", move || {
        ext_spawn_done.send("ext_spawn").unwrap();
    });
    let ext_fifo_done = done_tx;
    jobs.spawn_fifo("ext_fifo", move || ext_fifo_done.send("ext_fifo").unwrap());

    let (install_tx, install_rx) = mpsc::channel();
    let install_jobs = Arc::clone(&jobs);
    let install_thread = std::thread::spawn(move || {
        install_tx.send(()).unwrap();
        install_jobs.install("ext_install", || 9)
    });
    install_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    std::thread::sleep(Duration::from_millis(30));
    release_tx.send(()).unwrap();

    assert_eq!(install_thread.join().unwrap(), 9);
    for _ in 0..3 {
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    jobs.pool().install(|| ());
    Arc::try_unwrap(jobs)
        .ok()
        .expect("all jobs dropped")
        .finish()
        .unwrap();

    let events = read_events(&events_path);
    let job_events: Vec<_> = events.iter().filter(|e| e["kind"] == "job").collect();
    assert_eq!(job_events.len(), 6);

    let mut ids = BTreeSet::new();
    for event in &job_events {
        let id = event["job_id"].as_u64().unwrap();
        assert!(id >= 1 << 31);
        assert!(ids.insert(id));
        assert!(event["tid"].as_u64().is_some());
        assert!(event["unix_ns"].as_u64().is_some());
        assert!(event["pool_id"].as_str().unwrap().starts_with("rayon:"));
        assert!(event["pid"].as_u64().is_some());
        assert_eq!(event["status"], "completed");
        assert!(event["duration_ns"].as_u64().is_some());
    }

    let blocker = jobs_for(&events, "blocker")[0];
    assert_eq!(blocker["external"], true);
    assert_monotonic(blocker, true);
    assert!(blocker["duration_ns"].as_u64().unwrap() >= 10_000_000);

    for label in ["ext_spawn", "ext_fifo", "ext_install"] {
        let event = jobs_for(&events, label)[0];
        assert_eq!(event["external"], true, "{label}");
        assert_monotonic(event, true);
        assert!(
            event["queue_ns"].as_u64().unwrap() >= 10_000_000,
            "{label}: {event}"
        );
    }

    let inner_spawn = jobs_for(&events, "inner_spawn")[0];
    assert_eq!(inner_spawn["external"], false);
    assert_monotonic(inner_spawn, true);
    assert!(inner_spawn["queue_ns"].as_u64().unwrap() >= 10_000_000);

    let inner_install = jobs_for(&events, "inner_install")[0];
    assert_eq!(inner_install["external"], false);
    assert_monotonic(inner_install, false);

    let starts = events
        .iter()
        .filter(|e| e["kind"] == "job_start")
        .collect::<Vec<_>>();
    let ends = events
        .iter()
        .filter(|e| e["kind"] == "job_end")
        .collect::<Vec<_>>();
    assert!(starts.len() >= 2, "{starts:?}");
    assert_eq!(starts.len(), ends.len());
    assert!(starts.iter().all(|e| e["os"].is_object()));
    assert!(ends.iter().all(|e| e["os"].is_object()));
}

#[test]
fn panicking_nested_join_and_instrument_record_expected_status_and_fields() {
    let dir = tempfile::tempdir().unwrap();
    let events_path = dir.path().join("statuses.jsonl");
    let pool = single_pool();
    let other_pool = single_pool();
    let recorder =
        RayonRecorder::default().with_events(Arc::new(EventLog::to_path(&events_path).unwrap()));
    let jobs = recorder.pool(&pool, "statuses");

    jobs.install("outer", || {
        let err = catch_unwind(AssertUnwindSafe(|| {
            jobs.install("panicky", || panic!("boom"))
        }));
        assert!(err.is_err());
        assert_eq!(jobs.join("pair", || 1, || 2), (1, 2));
        pool.scope(|s| s.spawn(|_| jobs.instrument("cb", || {})()));
    });
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            jobs.join("panic_join", || panic!("left"), || 1)
        }))
        .is_err()
    );
    other_pool.install(jobs.instrument("wrong_pool", || {}));
    jobs.finish().unwrap();

    let events = read_events(&events_path);
    let outer = jobs_for(&events, "outer")[0];
    assert_eq!(outer["external"], true);
    assert_monotonic(outer, true);
    assert_eq!(outer["status"], "completed");

    let panicky = jobs_for(&events, "panicky")[0];
    assert_eq!(panicky["external"], false);
    assert_monotonic(panicky, false);
    assert_eq!(panicky["status"], "panicked");

    let pair = jobs_for(&events, "pair");
    assert_eq!(pair.len(), 2);
    assert_ne!(pair[0]["job_id"], pair[1]["job_id"]);
    for branch in pair {
        assert_eq!(branch["external"], false);
        assert_monotonic(branch, false);
        assert_eq!(branch["status"], "completed");
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"] == "join" && e["label"] == "pair")
            .count(),
        2
    );

    let cb = jobs_for(&events, "cb")[0];
    assert_eq!(cb["external"], false);
    assert_monotonic(cb, false);
    assert_eq!(cb["status"], "completed");
    assert!(cb["job_id"].as_u64().unwrap() >= 1 << 31);

    let panic_join = jobs_for(&events, "panic_join");
    assert_eq!(panic_join.len(), 2);
    let mut statuses: Vec<&str> = panic_join
        .iter()
        .map(|e| e["status"].as_str().unwrap())
        .collect();
    statuses.sort_unstable();
    // rayon-core's join_recover_from_panic still executes the right branch on panic.
    assert_eq!(statuses, ["completed", "panicked"]);
    for branch in panic_join {
        assert_eq!(branch["external"], false);
        assert_monotonic(branch, false);
    }

    assert_eq!(jobs_for(&events, "wrong_pool"), [] as [&Value; 0]);
}

#[test]
fn disabled_recorder_preserves_behavior() {
    let pool = single_pool();
    let jobs = RayonRecorder::default().pool(&pool, "disabled");
    let value = jobs.install("outer", || {
        let (a, b) = jobs.join("pair", || 20, || 22);
        jobs.instrument("cb", || a + b)()
    });
    assert_eq!(value, 42);
    assert!(catch_unwind(AssertUnwindSafe(|| jobs.install("panic", || panic!()))).is_err());
    jobs.finish().unwrap();
}

#[test]
fn summary_mode_emits_job_events_with_stable_ids() {
    let dir = tempfile::tempdir().unwrap();
    let stitch_path = dir.path().join("summary.hstl");
    let events_path = dir.path().join("summary.jsonl");
    let recorder = RayonRecorder::default()
        .with_stitch(Arc::new(
            TaskStitchRecorder::to_path(&stitch_path)
                .unwrap()
                .with_summary_only(true)
                .with_lifecycle_events(true),
        ))
        .with_events(Arc::new(EventLog::to_path(&events_path).unwrap()));
    let pool = single_pool();
    let jobs = recorder.pool(&pool, "summary");

    for i in 0..16 {
        assert_eq!(jobs.install("work", || i), i);
    }
    jobs.finish().unwrap();

    let events = read_events(&events_path);
    let work = jobs_for(&events, "work");
    assert_eq!(work.len(), 16);
    let ids: BTreeSet<u64> = work.iter().map(|e| e["job_id"].as_u64().unwrap()).collect();
    assert_eq!(ids.len(), 16);
    assert!(ids.iter().all(|&id| id >= 1 << 31));
    assert!(work.iter().all(|e| e["status"] == "completed"));
    for event in &work {
        assert_monotonic(event, true);
    }
    assert!(events.iter().any(|e| e["kind"] == "job_start"));
    assert!(events.iter().any(|e| e["kind"] == "job_end"));
}

#[cfg(feature = "runtime-metrics")]
#[test]
fn internal_spawn_records_queue_delay_without_inflating_global_queue_depth() {
    let dir = tempfile::tempdir().unwrap();
    let events_path = dir.path().join("internal.jsonl");
    let metrics_path = dir.path().join("metrics.jsonl");
    let pool = single_pool();
    let recorder = RayonRecorder::default()
        .with_events(Arc::new(EventLog::to_path(&events_path).unwrap()))
        .with_metrics(Arc::new(
            hotlap_rayon::RuntimeMetricsRecorder::to_path(&metrics_path).unwrap(),
        ));
    let jobs = recorder.pool(&pool, "internal");

    let (done_tx, done_rx) = mpsc::channel();
    jobs.install("outer", || {
        jobs.spawn("inner_spawn", move || done_tx.send(()).unwrap());
        let snap = jobs.snapshot().unwrap();
        assert_eq!(snap.num_alive_tasks, 2);
        assert_eq!(snap.global_queue_depth, 0);
        std::thread::sleep(Duration::from_millis(30));
    });
    done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    pool.install(|| ());
    jobs.finish().unwrap();

    let events = read_events(&events_path);
    let inner = jobs_for(&events, "inner_spawn")[0];
    assert_eq!(inner["external"], false);
    assert_eq!(inner["status"], "completed");
    assert_monotonic(inner, true);
    assert!(inner["queue_ns"].as_u64().unwrap() >= 10_000_000);
}
