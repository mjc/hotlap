//! Repeated, unprofiled Rayon thread-count experiments.
//!
//! shortcut: OS resource counters and observed pool identity are unavailable
//! without instrumenting the workload; upgrade when the process runner exposes
//! child accounting or workloads provide verifiable pool metadata.

use std::time::{Duration, Instant};

use crate::CliOutput;
use crate::cli::ScaleArgs;
use crate::process::{CommandRunner, CommandSpec};

#[derive(Debug)]
struct Trial {
    threads: usize,
    ordinal: usize,
    elapsed: Option<Duration>,
    failure: Option<String>,
}

#[derive(Debug)]
struct Summary {
    threads: usize,
    successful_trials: usize,
    median: Duration,
    min: Duration,
    max: Duration,
    mean: Duration,
    stddev: Duration,
}

/// Runs balanced unprofiled trials and reports measured wall-clock scaling.
///
/// # Errors
/// Returns an error when the experiment arguments are invalid or cancellation
/// prevents the experiment from completing.
pub fn run<R: CommandRunner>(
    args: &ScaleArgs,
    runner: &R,
) -> crate::backends::BackendResult<CliOutput> {
    validate(args)?;

    let mut trials = Vec::with_capacity(args.threads.len() * args.trials);
    for ordinal in 0..args.trials {
        // Rotating each round balances each requested size across positions in
        // the run order, limiting systematic warm-up and thermal bias.
        for offset in 0..args.threads.len() {
            if runner.cancellation_signal().is_some() {
                break;
            }
            let index = (ordinal + offset) % args.threads.len();
            let threads = args.threads[index];
            let mut command = CommandSpec::new(args.command[0].clone())
                .args(args.command.iter().skip(1).cloned())
                .env("RAYON_NUM_THREADS", threads.to_string())
                .interactive()
                .recording();
            // Keep machine-readable stdout free of child output.
            if args.json {
                command = command.capture_output();
            }

            let start = Instant::now();
            let result = runner.run(&command);
            let elapsed = start.elapsed();
            match result {
                Ok(output) if output.status_code == Some(0) => trials.push(Trial {
                    threads,
                    ordinal: ordinal + 1,
                    elapsed: Some(elapsed),
                    failure: None,
                }),
                Ok(output) => trials.push(Trial {
                    threads,
                    ordinal: ordinal + 1,
                    elapsed: None,
                    failure: Some(format!(
                        "command exited with {:?}{}",
                        output.status_code,
                        diagnostic_suffix(&output.stderr)
                    )),
                }),
                Err(error) => trials.push(Trial {
                    threads,
                    ordinal: ordinal + 1,
                    elapsed: None,
                    failure: Some(format!("could not run command: {error}")),
                }),
            }
        }
    }

    if let Some(signal) = runner.cancellation_signal() {
        let exit_code = u8::try_from(128 + signal).unwrap_or(1);
        return Ok(CliOutput {
            stderr: format!("scale experiment cancelled by signal {signal}\n"),
            exit_code,
            ..CliOutput::default()
        });
    }

    let complete = args.threads.iter().all(|threads| {
        trials
            .iter()
            .filter(|trial| trial.threads == *threads && trial.elapsed.is_some())
            .count()
            == args.trials
    });
    let summaries: Vec<_> = args
        .threads
        .iter()
        .filter_map(|threads| summarize(*threads, &trials))
        .collect();
    let baseline = summaries.iter().find(|summary| summary.threads == 1);

    let stdout = if args.json {
        render_json(args, &trials, &summaries, baseline, complete)
    } else {
        render_text(args, &trials, &summaries, baseline, complete)
    };
    Ok(CliOutput {
        stdout,
        exit_code: u8::from(!complete),
        ..CliOutput::default()
    })
}

fn validate(args: &ScaleArgs) -> crate::backends::BackendResult<()> {
    let invalid =
        |message: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, message.to_owned());
    if args.command.is_empty() || args.command[0].is_empty() {
        return Err(invalid("scale requires a command after --").into());
    }
    if args.threads.is_empty() || args.threads.contains(&0) {
        return Err(invalid("--threads must contain positive worker counts").into());
    }
    if args.threads.iter().any(|&n| u32::try_from(n).is_err()) {
        return Err(invalid("thread count exceeds the supported range").into());
    }
    let unique: std::collections::BTreeSet<_> = args.threads.iter().copied().collect();
    if unique.len() != args.threads.len() {
        return Err(invalid("--threads values must be unique").into());
    }
    if !unique.contains(&1) {
        return Err(invalid("--threads must include 1 as the baseline").into());
    }
    if args.trials == 0 || args.trials > 100 {
        return Err(invalid("--trials must be between 1 and 100").into());
    }
    Ok(())
}

fn diagnostic_suffix(stderr: &[u8]) -> String {
    let diagnostic = String::from_utf8_lossy(stderr);
    let diagnostic = diagnostic.trim();
    if diagnostic.is_empty() {
        String::new()
    } else {
        format!(": {diagnostic}")
    }
}

fn summarize(threads: usize, trials: &[Trial]) -> Option<Summary> {
    let mut values: Vec<_> = trials
        .iter()
        .filter(|trial| trial.threads == threads)
        .filter_map(|trial| trial.elapsed)
        .collect();
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let min = values[0];
    let max = *values.last()?;
    let median = if values.len() % 2 == 1 {
        values[values.len() / 2]
    } else {
        let left = values[values.len() / 2 - 1];
        left + values[values.len() / 2].saturating_sub(left) / 2
    };
    let mean_ns = values.iter().map(Duration::as_nanos).sum::<u128>() / values.len() as u128;
    let variance = values
        .iter()
        .map(|value| {
            let delta = value.as_nanos().abs_diff(mean_ns);
            delta.saturating_mul(delta)
        })
        .fold(0_u128, u128::saturating_add)
        / values.len() as u128;
    Some(Summary {
        threads,
        successful_trials: values.len(),
        median,
        min,
        max,
        mean: Duration::from_nanos(u64::try_from(mean_ns).unwrap_or(u64::MAX)),
        stddev: Duration::from_nanos(u64::try_from(variance.isqrt()).unwrap_or(u64::MAX)),
    })
}

fn render_text(
    args: &ScaleArgs,
    trials: &[Trial],
    summaries: &[Summary],
    baseline: Option<&Summary>,
    complete: bool,
) -> String {
    use std::fmt::Write as _;

    let mut output = String::new();
    let _ = writeln!(
        output,
        "hotlap scale: {} trial(s) per requested pool size",
        args.trials
    );
    let _ = writeln!(
        output,
        "status: {}",
        if complete {
            "complete"
        } else {
            "incomplete; no winner inferred"
        }
    );
    let _ = writeln!(
        output,
        "requested	ok	median	min..max	stdev	speedup	efficiency	observed pool"
    );
    for summary in summaries {
        let speedup = if complete {
            baseline.and_then(|base| measured_speedup(base.median, summary.median))
        } else {
            None
        };
        let efficiency = speedup.map(|value| {
            value / f64::from(u32::try_from(summary.threads).expect("validated pool size"))
        });
        let _ = writeln!(
            output,
            "{}\t{}/{}\t{}\t{}..{}\t{}\t{}\t{}\tunverified",
            summary.threads,
            summary.successful_trials,
            args.trials,
            format_duration(summary.median),
            format_duration(summary.min),
            format_duration(summary.max),
            format_duration(summary.stddev),
            speedup.map_or_else(|| "unavailable".to_owned(), |value| format!("{value:.3}x")),
            efficiency.map_or_else(
                || "unavailable".to_owned(),
                |value| format!("{:.1}%", value * 100.0)
            ),
        );
    }
    if trials.iter().any(|trial| trial.failure.is_some()) {
        let _ = writeln!(output, "\nfailed trials:");
        for trial in trials.iter().filter(|trial| trial.failure.is_some()) {
            let _ = writeln!(
                output,
                "  round {} at {} worker(s): {}",
                trial.ordinal,
                trial.threads,
                trial.failure.as_deref().unwrap_or("unknown failure")
            );
        }
    }
    let _ = writeln!(
        output,
        "\nevidence: wall time measured; CPU, scheduler, allocations, context switches, and hardware counters not collected"
    );
    let _ = writeln!(
        output,
        "warning: RAYON_NUM_THREADS is requested; explicit pools or application settings can override it, so observed pool size is unverified"
    );
    output
}

fn render_json(
    args: &ScaleArgs,
    trials: &[Trial],
    summaries: &[Summary],
    baseline: Option<&Summary>,
    complete: bool,
) -> String {
    let rows: Vec<_> = summaries
        .iter()
        .map(|summary| {
            let speedup = complete
                .then(|| baseline.and_then(|base| measured_speedup(base.median, summary.median)))
                .flatten();
            serde_json::json!({
                "requested_threads": summary.threads,
                "observed_threads": null,
                "observed_threads_status": "unverified",
                "successful_trials": summary.successful_trials,
                "expected_trials": args.trials,
                "median_wall_seconds": summary.median.as_secs_f64(),
                "min_wall_seconds": summary.min.as_secs_f64(),
                "max_wall_seconds": summary.max.as_secs_f64(),
                "mean_wall_seconds": summary.mean.as_secs_f64(),
                "stddev_wall_seconds": summary.stddev.as_secs_f64(),
                "speedup_vs_one_worker": speedup,
                "efficiency": speedup.map(|value| value / f64::from(u32::try_from(summary.threads).expect("validated pool size"))),
            })
        })
        .collect();
    let failures: Vec<_> = trials
        .iter()
        .filter_map(|trial| {
            trial.failure.as_ref().map(|failure| {
                serde_json::json!({
                    "round": trial.ordinal,
                    "requested_threads": trial.threads,
                    "error": failure,
                })
            })
        })
        .collect();
    format!(
        "{}\n",
        serde_json::json!({
            "status": if complete { "complete" } else { "incomplete" },
            "winner_inferred": false,
            "trials_per_thread_count": args.trials,
            "command": args.command,
            "results": rows,
            "failures": failures,
            "evidence": {
                "wall_time": "measured",
                "cpu": "not_collected",
                "scheduler": "not_collected",
                "allocations": "not_collected",
                "context_switches": "not_collected",
                "hardware_counters": "not_collected",
                "requested_pool_size": "RAYON_NUM_THREADS environment variable",
                "observed_pool_size": "unverified; explicit pools or application settings can override the request",
            }
        })
    )
}

fn format_duration(duration: Duration) -> String {
    format!("{:.6}s", duration.as_secs_f64())
}

fn measured_speedup(baseline: Duration, comparison: Duration) -> Option<f64> {
    (baseline > Duration::ZERO && comparison > Duration::ZERO)
        .then(|| baseline.as_secs_f64() / comparison.as_secs_f64())
}
