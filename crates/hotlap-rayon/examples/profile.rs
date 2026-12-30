use hotlap_rayon::RayonRecorder;
use rayon::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = RayonRecorder::from_env()?;
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
    let jobs = recorder.pool(&pool, "images");
    let sum = jobs.install("render", || {
        (0..1024)
            .into_par_iter()
            .map(jobs.map("tile", |x: u64| x * x))
            .sum::<u64>()
    });
    assert_eq!(sum, 357_389_824);
    let (left, right) = pool.join(
        jobs.instrument("left", || sum / 2),
        jobs.instrument("right", || sum / 2),
    );
    assert_eq!(left + right, sum);
    jobs.finish()?;
    Ok(())
}
