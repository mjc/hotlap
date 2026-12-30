use hotlap_rayon::{RayonRecorder, TaskStitchRecorder};
use rayon::prelude::*;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

fn pool() -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
}

#[test]
fn disabled_recording_preserves_borrows_results_and_panics() {
    let pool = pool();
    let jobs = RayonRecorder::default().pool(&pool, "test");
    let input = [1, 2, 3];
    let factor = 3;
    let output = jobs.install("outer", || {
        input
            .par_iter()
            .map(jobs.map("item", |&x| x * factor))
            .collect::<Vec<_>>()
    });
    assert_eq!(output, [3, 6, 9]);
    assert!(catch_unwind(AssertUnwindSafe(|| jobs.install("panic", || panic!()))).is_err());
    jobs.finish().unwrap();
}

#[test]
fn nested_work_records_lifecycle_and_recovers_after_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jobs.hstl");
    let recorder = RayonRecorder::default().with_stitch(Arc::new(
        TaskStitchRecorder::to_path(&path)
            .unwrap()
            .with_lifecycle_events(true),
    ));
    let pool = pool();
    let jobs = recorder.pool(&pool, "test");
    jobs.install("outer", || {
        let failure = catch_unwind(AssertUnwindSafe(|| jobs.install("panic", || panic!())));
        assert!(failure.is_err());
        pool.scope(|s| s.spawn(|_| jobs.instrument("scoped", || {})()));
    });
    jobs.finish().unwrap();
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..5], b"HSTL\x02");
    assert_eq!(bytes[5], 8);
    for label in ["outer", "panic", "scoped"] {
        assert!(bytes.windows(label.len()).any(|w| w == label.as_bytes()));
    }
}

#[cfg(feature = "runtime-metrics")]
mod metrics {
    use super::{Arc, AssertUnwindSafe, RayonRecorder, catch_unwind, pool};
    use hotlap_rayon::RuntimeMetricsRecorder;
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    fn recorder(path: &std::path::Path) -> RayonRecorder {
        RayonRecorder::default()
            .with_metrics(Arc::new(RuntimeMetricsRecorder::to_path(path).unwrap()))
    }

    #[test]
    fn snapshots_distinguish_running_from_queued_and_flush_at_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.jsonl");
        let pool = pool();
        let jobs = recorder(&path).pool(&pool, "one");
        let (started, running) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        jobs.spawn("running", move || {
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        running.recv_timeout(Duration::from_secs(10)).unwrap();
        let (done, end) = mpsc::channel();
        jobs.spawn_fifo("queued", move || done.send(()).unwrap());
        let now = jobs.snapshot().unwrap();
        assert_eq!((now.num_alive_tasks, now.global_queue_depth), (2, 1));
        assert_eq!(now.num_workers, 1);
        assert!(now.workers[0].total_busy_ns.unwrap() > 0);
        assert!(now.workers[0].park_count.is_none());
        release.send(()).unwrap();
        end.recv_timeout(Duration::from_secs(10)).unwrap();
        pool.install(|| ()); // the single worker has dropped its detached job
        jobs.finish().unwrap();
        let lines = std::fs::read_to_string(&path).unwrap();
        let snapshots: Vec<serde_json::Value> = lines
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(snapshots.len() >= 2);
        let last = snapshots.last().unwrap();
        assert_eq!(last["runtime_name"], "one");
        assert_eq!(last["num_alive_tasks"], 0);
        assert_eq!(last["global_queue_depth"], 0);
        assert_eq!(last["runtime_id"], snapshots[0]["runtime_id"]);
        assert!(
            last["workers"][0]["total_busy_ns"].as_u64().unwrap()
                >= now.workers[0].total_busy_ns.unwrap()
        );
    }

    #[test]
    fn nested_jobs_do_not_double_charge_busy_time_or_leak_on_panic() {
        let dir = tempfile::tempdir().unwrap();
        let a = pool();
        let b = pool();
        let writer = recorder(&dir.path().join("metrics"));
        let jobs = writer.pool(&a, "same");
        let other = writer.pool(&b, "same");
        let start = Instant::now();
        jobs.install("outer", || {
            let failure = catch_unwind(AssertUnwindSafe(|| {
                jobs.install("inner", || {
                    assert_eq!(jobs.snapshot().unwrap().num_alive_tasks, 2);
                    std::thread::sleep(Duration::from_millis(10));
                    panic!("propagate");
                })
            }));
            assert!(failure.is_err());
            assert_eq!(jobs.snapshot().unwrap().num_alive_tasks, 1);
        });
        let snap = jobs.snapshot().unwrap();
        let busy = snap.workers[0].total_busy_ns.unwrap();
        assert!(u128::from(busy) <= start.elapsed().as_nanos());
        assert!(busy >= 10_000_000);
        assert_eq!(snap.num_alive_tasks, 0);
        b.install(jobs.instrument("wrong pool", || {}));
        let after = jobs.snapshot().unwrap();
        assert_eq!(after.workers[0].total_busy_ns, Some(busy));
        let idle = other.snapshot().unwrap();
        assert_ne!(idle.runtime_id, snap.runtime_id);
        assert_eq!(idle.workers[0].total_busy_ns, Some(0));
        other.finish().unwrap();
        jobs.finish().unwrap();
    }
}

#[test]
fn global_parallel_iteration_uses_default_workers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("global.hstl");
    let recorder =
        RayonRecorder::default().with_stitch(Arc::new(TaskStitchRecorder::to_path(&path).unwrap()));
    let jobs = recorder.current_pool("global");
    let sum = (0_u32..32)
        .into_par_iter()
        .map(jobs.map("global_item", |x| x * 2))
        .sum::<u32>();
    assert_eq!(sum, 992);
    jobs.finish().unwrap();
    let bytes = std::fs::read(path).unwrap();
    assert!(bytes.windows(11).any(|w| w == b"global_item"));
}
