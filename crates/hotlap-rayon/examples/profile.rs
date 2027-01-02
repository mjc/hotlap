use hotlap_rayon::RayonRecorder;
use rayon::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let recorder = RayonRecorder::from_env()?;
    let jobs = recorder.build_pool("images", 2)?;
    let sum = jobs.install("render", || {
        (0..1024)
            .into_par_iter()
            .map(jobs.map("tile", |x: u64| x * x))
            .sum::<u64>()
    });
    assert_eq!(sum, 357_389_824);
    let (left, right) = jobs.join(
        "halves",
        jobs.instrument("left", || sum / 2),
        jobs.instrument("right", || sum / 2),
    );
    assert_eq!(left + right, sum);
    let profiled = jobs.install("sum", || {
        jobs.profile("squares", (0..1024_u64).into_par_iter().map(|n| n * n))
            .sum::<u64>()
    });
    assert_eq!(profiled, sum);
    jobs.finish()?;
    Ok(())
}
