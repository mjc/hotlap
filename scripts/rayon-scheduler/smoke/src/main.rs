use rayon_core::{join, ThreadPoolBuilder};
use std::sync::mpsc::channel;
use std::time::Duration;

fn main() {
    // With one worker, the second branch has to take the inline path.
    let local = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    assert_eq!(local.install(|| join(|| 1, || 2)), (1, 2));

    // Hold the submitting worker until another worker takes the second branch.
    let pool = ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let (tx, rx) = channel();
    pool.install(move || {
        join(
            move || rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            move || tx.send(()).unwrap(),
        );
    });
}
