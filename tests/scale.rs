use std::sync::Mutex;

use hotlap::cli::{Cli, ScaleArgs};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

#[derive(Default)]
struct RecordingRunner {
    commands: Mutex<Vec<CommandSpec>>,
    statuses: Mutex<Vec<Option<i32>>>,
}

impl CommandRunner for RecordingRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        let status_code = {
            let mut statuses = self.statuses.lock().unwrap();
            if statuses.is_empty() {
                Some(0)
            } else {
                statuses.remove(0)
            }
        };
        Ok(CommandOutput {
            status_code,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

fn parsed(args: &[&str]) -> Cli {
    Cli::parse_from(args.iter().copied())
}

#[test]
fn scale_preserves_command_arguments_and_rotates_requested_counts() {
    let runner = RecordingRunner::default();
    let output = hotlap::run_parsed_cli_with_runner(
        parsed(&[
            "hotlap",
            "scale",
            "--threads",
            "1,2,4",
            "--trials",
            "2",
            "--",
            "fixture workload",
            "--items",
            "17",
        ]),
        &runner,
    )
    .unwrap();

    assert_eq!(output.exit_code, 0);
    let commands = runner.commands.lock().unwrap();
    assert_eq!(commands.len(), 6);
    let requested: Vec<_> = commands
        .iter()
        .map(|command| {
            command
                .env
                .iter()
                .find(|(key, _)| key == "RAYON_NUM_THREADS")
                .unwrap()
                .1
                .as_str()
        })
        .collect();
    assert_eq!(requested, ["1", "2", "4", "2", "4", "1"]);
    assert_eq!(commands[0].program, "fixture workload");
    assert_eq!(commands[0].args, ["--items", "17"]);
    assert!(
        commands
            .iter()
            .all(|command| command.purpose == hotlap::process::CommandPurpose::Recording)
    );
    assert!(commands.iter().all(|command| !command.capture_output));
    assert!(
        commands
            .iter()
            .all(|command| command.env.len() == 1 && command.env[0].0 == "RAYON_NUM_THREADS")
    );
    assert!(output.stdout.contains("observed pool size is unverified"));
    assert!(output.stdout.contains("min..max\tstdev"));
    assert!(output.stdout.contains(
        "CPU, scheduler, allocations, context switches, and hardware counters not collected"
    ));
}

#[test]
fn scale_keeps_failed_trials_and_suppresses_speedup_when_incomplete() {
    let runner = RecordingRunner {
        commands: Mutex::new(Vec::new()),
        statuses: Mutex::new(vec![Some(0), Some(2), Some(0), Some(0)]),
    };
    let output = hotlap::run_parsed_cli_with_runner(
        parsed(&[
            "hotlap",
            "scale",
            "--threads",
            "1,2",
            "--trials",
            "2",
            "--json",
            "--",
            "fixture",
        ]),
        &runner,
    )
    .unwrap();

    assert_eq!(output.exit_code, 1);
    let report: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(report["status"], "incomplete");
    assert_eq!(report["winner_inferred"], false);
    assert_eq!(report["failures"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["results"][0]["observed_threads"],
        serde_json::Value::Null
    );
    assert_eq!(
        report["results"][0]["speedup_vs_one_worker"],
        serde_json::Value::Null
    );
}

#[test]
fn scale_rejects_invalid_comparison_without_running_a_command() {
    let runner = RecordingRunner::default();
    let args = ScaleArgs {
        threads: vec![2, 4],
        trials: 1,
        json: false,
        command: vec!["fixture".to_owned()],
    };
    let error = hotlap::scale::run(&args, &runner).unwrap_err();
    assert!(error.to_string().contains("include 1 as the baseline"));
    assert_eq!(runner.commands.lock().unwrap().len(), 0);
}
