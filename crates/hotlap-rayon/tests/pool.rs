use hotlap_rayon::{EventLog, RayonRecorder, TaskStitchRecorder};
use rayon::prelude::*;
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, mpsc},
    thread::ThreadId,
    time::Duration,
};

fn read_events(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn stitch_recorder(path: &std::path::Path) -> RayonRecorder {
    RayonRecorder::default().with_stitch(Arc::new(
        TaskStitchRecorder::to_path(path)
            .unwrap()
            .with_lifecycle_events(true),
    ))
}

#[test]
fn disabled_owned_pool_preserves_handlers_borrows_results_and_panics() {
    let starts = Arc::new(Mutex::new(Vec::new()));
    let exits = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel();
    let done_tx = Mutex::new(done_tx);
    let starts_cb = Arc::clone(&starts);
    let exits_cb = Arc::clone(&exits);

    let jobs = RayonRecorder::default()
        .pool_builder("disabled")
        .num_threads(2)
        .thread_name(|i| format!("disabled-{i}"))
        .stack_size(2 * 1024 * 1024)
        .start_handler(move |i| starts_cb.lock().unwrap().push(i))
        .exit_handler(move |i| {
            exits_cb.lock().unwrap().push(i);
            let _ = done_tx.lock().unwrap().send(i);
        })
        .build()
        .unwrap();

    let factor = 3;
    let (sum, doubled) = jobs.join(
        "split",
        || {
            [1, 2, 3]
                .par_iter()
                .map(jobs.map("item", |&x| x * factor))
                .sum::<i32>()
        },
        || jobs.install("nested", || factor * 2),
    );
    assert_eq!((sum, doubled), (18, 6));
    assert!(
        catch_unwind(AssertUnwindSafe(|| jobs.join(
            "panic",
            || panic!("boom"),
            || 1
        )))
        .is_err()
    );

    jobs.finish().unwrap();
    let mut seen = Vec::new();
    for _ in 0..2 {
        seen.push(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    seen.sort_unstable();
    assert_eq!(seen, [0, 1]);
    starts.lock().unwrap().sort_unstable();
    exits.lock().unwrap().sort_unstable();
    assert_eq!(*starts.lock().unwrap(), [0, 1]);
    assert_eq!(*exits.lock().unwrap(), [0, 1]);
}

#[test]
fn enabled_owned_pool_runs_worker_lifecycle_hooks_on_matching_threads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lifecycle.hstl");
    let starts: Arc<Mutex<BTreeMap<usize, ThreadId>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let exits: Arc<Mutex<BTreeMap<usize, ThreadId>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let starts_cb = Arc::clone(&starts);
    let exits_cb = Arc::clone(&exits);

    let jobs = stitch_recorder(&path)
        .pool_builder("owned")
        .num_threads(2)
        .thread_name(|i| format!("hotlap-owned-{i}"))
        .start_handler(move |i| {
            starts_cb
                .lock()
                .unwrap()
                .insert(i, std::thread::current().id());
        })
        .exit_handler(move |i| {
            exits_cb
                .lock()
                .unwrap()
                .insert(i, std::thread::current().id());
        })
        .build()
        .unwrap();

    let (a, b) = jobs.join(
        "work",
        || jobs.pool().current_thread_index().unwrap(),
        || jobs.pool().current_thread_index().unwrap(),
    );
    assert!(a < 2 && b < 2);
    jobs.finish().unwrap();

    // `finish()` waits for every worker exit hook before returning.
    let starts = starts.lock().unwrap();
    let exits = exits.lock().unwrap();
    assert_eq!(starts.len(), 2);
    assert_eq!(*starts, *exits);
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..5], b"HSTL\x02");
    assert!(bytes.windows(4).any(|w| w == b"work"));
}

#[test]
fn event_log_records_worker_lifetimes_and_join_context() {
    let dir = tempfile::tempdir().unwrap();
    let events_path = dir.path().join("events.jsonl");
    let stitch_path = dir.path().join("events.hstl");
    let recorder = stitch_recorder(&stitch_path)
        .with_events(Arc::new(EventLog::to_path(&events_path).unwrap()));
    let jobs = recorder.build_pool("lifecycle-events", 2).unwrap();

    // Force the right branch onto the second worker so `migrated` is true on
    // right and false on left even though `join` is called from outside the pool.
    let (right_started_tx, right_started_rx) = mpsc::channel();
    let (left_worker, right_worker) = jobs.join(
        "stolen_join",
        move || {
            right_started_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            rayon::current_thread_index().unwrap()
        },
        || {
            let idx = jobs.pool().current_thread_index().unwrap();
            right_started_tx.send(()).unwrap();
            idx
        },
    );
    assert_ne!(left_worker, right_worker);
    jobs.finish().unwrap();

    let events = read_events(&events_path);
    let mut started = BTreeMap::new();
    let mut exited = BTreeMap::new();
    for event in &events {
        match event["kind"].as_str() {
            Some("worker_start") => {
                let worker = event["worker"].as_u64().unwrap();
                let tid = event["tid"].as_u64().unwrap();
                assert!(event["pool_id"].as_str().unwrap().starts_with("rayon:"));
                assert!(event["unix_ns"].as_u64().is_some());
                assert!(started.insert(worker, tid).is_none());
            }
            Some("worker_exit") => {
                let worker = event["worker"].as_u64().unwrap();
                let tid = event["tid"].as_u64().unwrap();
                assert!(event["pool_id"].as_str().unwrap().starts_with("rayon:"));
                assert!(event["unix_ns"].as_u64().is_some());
                assert!(exited.insert(worker, tid).is_none());
            }
            _ => {}
        }
    }
    assert_eq!(started.len(), 2);
    assert_eq!(started, exited);

    let joins: Vec<_> = events
        .iter()
        .filter(|e| e["kind"] == "join" && e["label"] == "stolen_join")
        .collect();
    assert_eq!(joins.len(), 2);
    let left = joins.iter().find(|e| e["branch"] == "left").unwrap();
    let right = joins.iter().find(|e| e["branch"] == "right").unwrap();
    assert_eq!(left["migrated"], false);
    assert_eq!(right["migrated"], true);
    assert!(left["pending"].is_boolean());
    assert!(right["pending"].is_boolean());
    assert!(left["duration_ns"].as_u64().is_some());
    assert!(right["duration_ns"].as_u64().is_some());
    assert_eq!(left["worker"], left_worker);
    assert_eq!(right["worker"], right_worker);
    assert_eq!(left["tid"], started[&(left_worker as u64)]);
    assert_eq!(right["tid"], started[&(right_worker as u64)]);
}

#[test]
fn single_worker_join_reports_pending_and_non_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let events_path = dir.path().join("single.jsonl");
    let recorder =
        RayonRecorder::default().with_events(Arc::new(EventLog::to_path(&events_path).unwrap()));
    let jobs = recorder.build_pool("single", 1).unwrap();

    // Call from outside the pool: left must still report migrated == false.
    let (a, b) = jobs.join("local", || 10, || 20);
    assert_eq!((a, b), (10, 20));
    jobs.finish().unwrap();

    let events = read_events(&events_path);
    let joins: Vec<_> = events.iter().filter(|e| e["kind"] == "join").collect();
    assert_eq!(joins.len(), 2);
    let left = joins.iter().find(|e| e["branch"] == "left").unwrap();
    let right = joins.iter().find(|e| e["branch"] == "right").unwrap();
    assert_eq!(left["migrated"], false);
    assert_eq!(left["pending"], true);
    assert_eq!(right["migrated"], false);
    assert_eq!(right["pending"], false);
}

#[test]
fn build_pool_drop_without_finish_still_exits_workers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drop.hstl");
    let (exit_tx, exit_rx) = mpsc::channel();
    let exit_tx = Mutex::new(exit_tx);

    let jobs = stitch_recorder(&path)
        .pool_builder("drop")
        .num_threads(2)
        .exit_handler(move |i| exit_tx.lock().unwrap().send(i).unwrap())
        .build()
        .unwrap();
    let value = jobs.install("quick", || 42);
    assert_eq!(value, 42);
    drop(jobs);

    let mut exited = [
        exit_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        exit_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
    ];
    exited.sort_unstable();
    assert_eq!(exited, [0, 1]);
}

#[test]
fn join_runs_inside_explicit_pool_and_handles_panics_and_nesting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("join.hstl");
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(2)
        .build()
        .unwrap();
    let jobs = stitch_recorder(&path).pool(&pool, "explicit");

    let (left_idx, right_idx) = jobs.join(
        "outer_join",
        || pool.current_thread_index(),
        || pool.current_thread_index(),
    );
    assert!(left_idx.is_some());
    assert!(right_idx.is_some());

    // Force the right branch to steal onto the second worker.
    let (right_started_tx, right_started_rx) = mpsc::channel();
    let (left_worker, right_worker) = jobs.join(
        "stolen_join",
        move || {
            right_started_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            rayon::current_thread_index().unwrap()
        },
        || {
            let idx = pool.current_thread_index().unwrap();
            right_started_tx.send(()).unwrap();
            idx
        },
    );
    assert_ne!(left_worker, right_worker);

    // Nested join and panic recovery on both branches.
    let nested = jobs.install("outer", || jobs.join("inner_join", || 20, || 22));
    assert_eq!(nested, (20, 22));
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            jobs.join("panic_left", || panic!("left"), || 1)
        }))
        .is_err()
    );
    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            jobs.join("panic_right", || 1, || panic!("right"))
        }))
        .is_err()
    );
    jobs.finish().unwrap();

    let bytes = std::fs::read(path).unwrap();
    for label in [
        "outer_join",
        "stolen_join",
        "outer",
        "inner_join",
        "panic_left",
        "panic_right",
    ] {
        assert!(bytes.windows(label.len()).any(|w| w == label.as_bytes()));
    }
}

#[cfg(feature = "runtime-metrics")]
mod metrics {
    use super::*;
    use hotlap_rayon::RuntimeMetricsRecorder;

    #[test]
    fn owned_pool_join_tracks_alive_tasks_and_busy_time() {
        let dir = tempfile::tempdir().unwrap();
        let metrics_path = dir.path().join("metrics.jsonl");
        let stitch_path = dir.path().join("join.hstl");
        let recorder = RayonRecorder::default()
            .with_stitch(Arc::new(TaskStitchRecorder::to_path(&stitch_path).unwrap()))
            .with_metrics(Arc::new(
                RuntimeMetricsRecorder::to_path(&metrics_path).unwrap(),
            ));
        let jobs = recorder.build_pool("metric-pool", 1).unwrap();

        let (left_pending, right_pending) = jobs.join(
            "single_worker_join",
            || {
                let pending = jobs.pool().current_thread_has_pending_tasks();
                std::thread::sleep(Duration::from_millis(5));
                pending
            },
            || jobs.pool().current_thread_has_pending_tasks(),
        );
        assert_eq!(left_pending, Some(true));
        assert_eq!(right_pending, Some(false));

        let snap = jobs.snapshot().unwrap();
        assert_eq!(snap.num_workers, 1);
        assert_eq!(snap.num_alive_tasks, 0);
        assert!(snap.workers[0].total_busy_ns.unwrap() >= 5_000_000);
        jobs.finish().unwrap();

        let lines = std::fs::read_to_string(&metrics_path).unwrap();
        let snapshots: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(snapshots.len() >= 2);
        assert_eq!(snapshots.last().unwrap()["runtime_name"], "metric-pool");
        assert_eq!(snapshots.last().unwrap()["num_alive_tasks"], 0);
    }
}
