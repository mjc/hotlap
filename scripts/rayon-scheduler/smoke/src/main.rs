use rayon_core::observer::{self, Event, EventKind, SchedulerObserver};
use rayon_core::{join, ThreadPoolBuilder};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

fn run_inline_and_stolen() {
    let local = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    assert_eq!(local.install(|| join(|| 1, || 2)), (1, 2));

    let pool = ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let (tx, rx) = channel();
    pool.install(move || {
        join(
            move || rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            move || tx.send(()).unwrap(),
        );
    });
}

fn run_explicit_join_wait() {
    let pool = ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let (started_tx, started_rx) = channel();
    pool.install(move || {
        let (a, b) = join(
            move || {
                started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                10
            },
            move || {
                started_tx.send(()).unwrap();
                // Keep job_b alive briefly so job_a enters wait_until on job_b's latch.
                thread::sleep(Duration::from_millis(15));
                20
            },
        );
        assert_eq!(a + b, 30);
    });
}

fn run_panic_wait_recovery() {
    let pool = ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let (started_tx, started_rx) = channel();
    let b_finished = AtomicBool::new(false);
    let b_ref = &b_finished;
    let res = catch_unwind(AssertUnwindSafe(|| {
        pool.install(|| {
            join(
                move || {
                    started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    panic!("smoke-panic");
                },
                move || {
                    started_tx.send(()).unwrap();
                    thread::sleep(Duration::from_millis(15));
                    b_ref.store(true, Ordering::Release);
                },
            )
        })
    }));
    assert!(res.is_err());
    assert!(b_finished.load(Ordering::Acquire));
}

fn run_park_wake_and_saturation() {
    let pool = ThreadPoolBuilder::new().num_threads(4).build().unwrap();
    // Let workers park before injecting external work.
    thread::sleep(Duration::from_millis(10));
    let (tx, rx) = channel();
    pool.spawn(move || {
        tx.send(42).unwrap();
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), 42);

    fn sum_tree(depth: u32) -> u64 {
        if depth == 0 {
            return 1;
        }
        let (l, r) = join(|| sum_tree(depth - 1), || sum_tree(depth - 1));
        l + r
    }

    // 2^10 leaves = 1024 leaves, 1023 joins (> WORKER_BUF_CAP of 256 events/worker).
    let total = pool.install(|| sum_tree(10));
    assert_eq!(total, 1024);
}

fn run_observer_mode() {
    #[derive(Default)]
    struct RecordingObserver {
        counts: Mutex<HashMap<&'static str, usize>>,
        last_mono: Mutex<HashMap<u64, u64>>,
    }

    impl SchedulerObserver for RecordingObserver {
        fn on_event(&self, event: Event) {
            assert_eq!(event.pid, std::process::id());
            if let Some(tid) = event.tid {
                let mut last = self.last_mono.lock().unwrap();
                if let Some(prev) = last.insert(tid, event.mono_ns) {
                    assert!(
                        event.mono_ns >= prev,
                        "mono_ns went backwards on tid {tid}: {prev} -> {}",
                        event.mono_ns
                    );
                }
            }
            if event.kind != EventKind::Loss {
                assert!(event.pool_id.is_some());
            }
            *self
                .counts
                .lock()
                .unwrap()
                .entry(event.kind.as_str())
                .or_default() += 1;
        }
    }

    let obs: &'static RecordingObserver = Box::leak(Box::new(RecordingObserver::default()));
    assert!(observer::set_observer(obs).is_ok());
    assert!(observer::is_enabled());
    run_inline_and_stolen();
    run_explicit_join_wait();
    run_park_wake_and_saturation();
    observer::flush();

    let counts = obs.counts.lock().unwrap();
    for kind in [
        "enqueue",
        "dequeue",
        "steal",
        "start",
        "end",
        "join_wait",
        "join_resume",
    ] {
        assert!(
            counts.get(kind).copied().unwrap_or(0) > 0,
            "custom observer missed {kind}: {counts:?}"
        );
    }
    println!("custom observer verified: {counts:?}");
}

fn run_observer_panic_mode() {
    struct PanicObserver {
        calls: AtomicUsize,
    }

    impl SchedulerObserver for PanicObserver {
        fn on_event(&self, _event: Event) {
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                panic!("observer panic must not abort rayon");
            }
        }
    }

    let obs: &'static PanicObserver = Box::leak(Box::new(PanicObserver {
        calls: AtomicUsize::new(0),
    }));
    assert!(observer::set_observer(obs).is_ok());
    run_inline_and_stolen();
    let calls = obs.calls.load(Ordering::Relaxed);
    assert!(calls > 1, "expected observer to keep receiving events: {calls}");
    println!("observer panic recovery verified: calls={calls}");
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("disabled") | Some("io-fail") => run_inline_and_stolen(),
        Some("observer") => run_observer_mode(),
        Some("observer-panic") => run_observer_panic_mode(),
        None | Some("trace") => {
            run_inline_and_stolen();
            run_explicit_join_wait();
            run_panic_wait_recovery();
            run_park_wake_and_saturation();
        }
        Some(other) => panic!("unknown smoke mode: {other}"),
    }
}
