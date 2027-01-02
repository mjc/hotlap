use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use hotlap::cli::Cli;
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use hotlap::tools::{ResolvedTool, ToolSource, ToolSpec};
use serde_json::Value;

fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).expect("write script");
    let mut perms = std::fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod");
}

#[test]
fn hstl_backend_runs_without_tokio_console_or_unstable_flags() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("run");
    let script = dir.path().join("fake-app.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
cat > "$HOTLAP_RUNTIME_METRICS_LOG" <<'EOF'
{"schema_version":1,"unix_ns":1700000000000000000,"num_workers":2,"num_alive_tasks":2,"global_queue_depth":0,"workers":[{"worker":0,"total_busy_ns":10000000,"park_count":1,"park_unpark_count":2},{"worker":1,"total_busy_ns":5000000,"park_count":2,"park_unpark_count":4}]}
{"schema_version":1,"unix_ns":1700000001000000000,"num_workers":2,"num_alive_tasks":5,"global_queue_depth":2,"workers":[{"worker":0,"total_busy_ns":510000000,"park_count":3,"park_unpark_count":6},{"worker":1,"total_busy_ns":105000000,"park_count":5,"park_unpark_count":10}]}
EOF
"#,
    );

    let output = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--out",
        out.to_str().expect("out utf8"),
        "--",
        script.to_str().expect("script utf8"),
    ])
    .expect("hotlap async --async-backend hstl should succeed");
    assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);

    let summary_json: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("summary.json")).expect("summary"))
            .expect("valid summary.json");
    let inst = &summary_json["instrumentation"];
    assert_eq!(inst["runtime"], "tokio");
    assert_eq!(inst["instrumentation"], "runtime_metrics");
    assert_eq!(inst["coverage"], "runtime_wide");
    assert_eq!(inst["tokio_unstable"], false);
    assert_eq!(inst["capabilities"]["runtime_metrics"], true);
    assert_eq!(inst["capabilities"]["poll_intervals"], false);
    assert_eq!(inst["capabilities"]["os_thread_attribution"], false);
    assert_eq!(inst["capabilities"]["runtime_wide_task_observation"], false);
    assert_eq!(inst["capabilities"]["scheduling_delay"], false);
    assert_eq!(inst["capabilities"]["wake_attribution"], false);
    assert_eq!(summary_json["runtime_metrics"]["snapshot_count"], 2);
    assert_eq!(summary_json["runtime_metrics"]["peak_alive_tasks"], 5);
    assert_eq!(
        summary_json["runtime_metrics"]["peak_global_queue_depth"],
        2
    );

    let run_json: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("run.json")).expect("run.json"))
            .expect("valid run.json");
    assert_eq!(run_json["actual_backend"], "hstl");

    let capture_json: Value = serde_json::from_str(
        &std::fs::read_to_string(out.join("capture.json")).expect("capture.json"),
    )
    .expect("valid capture.json");
    assert_eq!(capture_json["schema_version"], 1);
    assert!(out.join("summary.txt").is_file());
    let summary_txt = std::fs::read_to_string(out.join("summary.txt")).expect("summary.txt");
    assert!(summary_txt.contains("runtime_metrics"));
}

#[test]
fn hstl_backend_summarizes_multiple_tagged_runtimes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("run");
    let script = dir.path().join("fake-sharded-app.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
cat > "$HOTLAP_RUNTIME_METRICS_LOG" <<'EOF'
{"schema_version":1,"unix_ns":1700000000000000000,"runtime_id":"1","runtime_name":"control","num_workers":1,"num_alive_tasks":1,"global_queue_depth":0,"workers":[{"worker":0,"total_busy_ns":1000000,"park_count":1,"park_unpark_count":2}]}
{"schema_version":1,"unix_ns":1700000000000000000,"runtime_id":"2","runtime_name":"worker-0","num_workers":1,"num_alive_tasks":4,"global_queue_depth":1,"workers":[{"worker":0,"total_busy_ns":10000000,"park_count":2,"park_unpark_count":4}]}
{"schema_version":1,"unix_ns":1700000001000000000,"runtime_id":"1","runtime_name":"control","num_workers":1,"num_alive_tasks":1,"global_queue_depth":0,"workers":[{"worker":0,"total_busy_ns":3000000,"park_count":2,"park_unpark_count":4}]}
{"schema_version":1,"unix_ns":1700000001000000000,"runtime_id":"2","runtime_name":"worker-0","num_workers":1,"num_alive_tasks":6,"global_queue_depth":2,"workers":[{"worker":0,"total_busy_ns":810000000,"park_count":10,"park_unpark_count":20}]}
EOF
"#,
    );

    let output = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--out",
        out.to_str().expect("out utf8"),
        "--",
        script.to_str().expect("script utf8"),
    ])
    .expect("hotlap async --async-backend hstl should succeed");
    assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);

    let summary_json: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("summary.json")).expect("summary"))
            .expect("valid summary.json");
    let rm = &summary_json["runtime_metrics"];
    assert_eq!(rm["snapshot_count"], 4);
    assert_eq!(rm["num_workers"], 2);
    assert_eq!(rm["workers"].as_array().expect("workers").len(), 0);
    let runtimes = rm["runtimes"].as_array().expect("runtimes array");
    assert_eq!(runtimes.len(), 2);
    assert_eq!(runtimes[0]["runtime_name"], "control");
    assert_eq!(runtimes[1]["runtime_name"], "worker-0");
    assert_eq!(runtimes[1]["workers"][0]["busy_ns_delta"], 800_000_000);

    let summary_txt = std::fs::read_to_string(out.join("summary.txt")).expect("summary.txt");
    assert!(summary_txt.contains("runtimes: 2"));
    assert!(summary_txt.contains("runtime control (id 1):"));
    assert!(summary_txt.contains("runtime worker-0 (id 2):"));
}

#[test]
fn hstl_backend_rejects_endpoint_and_offcpu_method() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--async-endpoint",
        "http://127.0.0.1:6669",
        "--out",
        dir.path().to_str().expect("out utf8"),
        "--",
        "true",
    ])
    .expect_err("endpoint should be rejected with hstl");
    assert!(err.to_string().contains("hstl"), "{err}");

    let err = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--offcpu-method",
        "bpftrace",
        "--out",
        dir.path().to_str().expect("out utf8"),
        "--",
        "true",
    ])
    .expect_err("offcpu-method should be rejected with hstl");
    let msg = err.to_string();
    assert!(
        msg.contains("hstl") || msg.contains("Linux recorders only"),
        "{msg}"
    );
}

#[test]
fn hstl_backend_routes_standalone_dispatch_through_injected_runner() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("run");
    let runner = RecordingRunner::default();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--out",
        out.to_str().expect("out utf8"),
        "--",
        "my-hstl-app",
        "--serve",
    ]);

    let output = hotlap::run_parsed_cli_with_runner(cli, &runner)
        .expect("standalone hstl should run through injected runner");
    assert_eq!(output.exit_code, 0, "stderr: {}", output.stderr);

    let commands = runner.commands();
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command.program, "my-hstl-app");
    assert_eq!(command.args, vec!["--serve"]);
    let stitch_env = command
        .env
        .iter()
        .find(|(key, _)| key == "HOTLAP_STITCH_LOG")
        .map(|(_, value)| value.as_str());
    let metrics_env = command
        .env
        .iter()
        .find(|(key, _)| key == "HOTLAP_RUNTIME_METRICS_LOG")
        .map(|(_, value)| value.as_str());
    assert_eq!(
        stitch_env,
        Some(
            out.join("profile.raw.task-stitch.hstl")
                .to_str()
                .expect("utf8")
        )
    );
    assert_eq!(
        metrics_env,
        Some(
            out.join("profile.raw.runtime-metrics.jsonl")
                .to_str()
                .expect("utf8")
        )
    );
}

#[test]
fn hstl_backend_rejects_duration_secs_before_launching() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("run");
    let runner = RecordingRunner::default();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--duration-secs",
        "10",
        "--out",
        out.to_str().expect("out utf8"),
        "--",
        "my-hstl-app",
    ]);

    let err = hotlap::run_parsed_cli_with_runner(cli, &runner)
        .expect_err("standalone hstl must reject --duration-secs");
    assert!(err.to_string().contains("--duration-secs"), "{err}");
    assert_eq!(runner.commands(), [] as [CommandSpec; 0]);
}

#[test]
fn hstl_dual_capture_preserves_metadata_distinct_completion_and_stitch_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("run");
    let script = dir.path().join("fake-dual-app.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
printf '%s\n' '{"kind":"pool","pool_id":"rayon:1","name":"images","tid":1,"unix_ns":0,"workers":2}' '{"kind":"worker_start","pool_id":"rayon:1","tid":8,"worker":0,"unix_ns":1,"os":{"cpu_ns":1}}' '{"kind":"worker_exit","pool_id":"rayon:1","tid":8,"worker":0,"unix_ns":2001,"os":{"cpu_ns":301}}' > "$HOTLAP_RAYON_LOG"
printf '{"tid":1,"start_ns":0,"end_ns":1000,"task_id":7,"label":"worker"}\n' > "$HOTLAP_STITCH_LOG"
printf '{"schema_version":1,"unix_ns":1700000000000000000,"num_workers":1,"num_alive_tasks":2,"global_queue_depth":0,"workers":[{"worker":0,"total_busy_ns":1000,"park_count":1,"park_unpark_count":1}]}\n' > "$HOTLAP_RUNTIME_METRICS_LOG"
exit 7
"#,
    );

    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--with-os-threads",
        "--duration-secs",
        "5",
        "--out",
        out.to_str().expect("out utf8"),
        "--",
        script.to_str().expect("script utf8"),
    ]);
    let before_ms = unix_ms_now();
    let output = hotlap::run_parsed_cli_with_runner_on_platform(cli, &DualBpftraceRunner, "linux")
        .expect("dual hstl capture should complete");
    let after_ms = unix_ms_now();

    assert_eq!(output.exit_code, 7, "stderr: {}", output.stderr);

    let script_str = script.to_str().expect("script utf8");
    assert_eq!(
        std::fs::read_to_string(out.join("command.txt")).expect("command.txt"),
        format!("{script_str}\n")
    );

    let run_json: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("run.json")).expect("run.json"))
            .expect("valid run.json");
    assert_eq!(run_json["command"], serde_json::json!([script_str]));
    assert_eq!(run_json["duration_secs"], 5);
    let started_at = run_json["started_at_unix_ms"]
        .as_u64()
        .map(u128::from)
        .expect("started_at_unix_ms");
    assert!(
        started_at >= before_ms && started_at <= after_ms,
        "started_at={started_at} not in [{before_ms}, {after_ms}]"
    );

    let dual = &run_json["measurement"]["dual_completion"];
    assert_eq!(dual["tasks"]["recorder_status"], 0);
    assert_eq!(dual["tasks"]["workload"]["outcome"], "unobserved");
    assert_eq!(dual["os_threads"]["workload"]["outcome"], "completed");
    assert_eq!(dual["os_threads"]["workload"]["exit_status"], 7);
    assert_eq!(dual["exit_code"], 7);

    let stitch_contents = std::fs::read_to_string(out.join("profile.raw.task-stitch.hstl"))
        .expect("profile.raw.task-stitch.hstl");
    assert!(
        stitch_contents.contains("\"worker\""),
        "stitch log was truncated or corrupted: {stitch_contents:?}"
    );

    let summary_json: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("summary.json")).expect("summary"))
            .expect("valid summary.json");
    let worker = &summary_json["rayon"]["pools"]["rayon:1"]["workers"]["8"];
    assert_eq!(worker["cpu_ns"], 300);
    assert_eq!(worker["os_capture"]["blocked_ns"], 1300);
    assert_eq!(summary_json["instrumentation"]["runtime"], "mixed");
    assert_eq!(summary_json["stitch"]["overall"]["count"], 1);
    assert_eq!(summary_json["runtime_metrics"]["snapshot_count"], 1);
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

#[derive(Default)]
struct RecordingRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl RecordingRunner {
    fn commands(&self) -> Vec<CommandSpec> {
        self.commands.lock().expect("commands lock").clone()
    }
}

impl CommandRunner for RecordingRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands
            .lock()
            .expect("commands lock")
            .push(command.clone());
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

struct DualBpftraceRunner;

impl CommandRunner for DualBpftraceRunner {
    fn resolve_tool(&self, tool: &ToolSpec) -> std::io::Result<ResolvedTool> {
        Ok(ResolvedTool {
            name: tool.name.to_owned(),
            path: tool.name.to_owned(),
            source: ToolSource::Path,
            version: Some("fake".to_owned()),
            launch_program: tool.name.to_owned(),
            launch_args: Vec::new(),
        })
    }

    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        assert_eq!(command.program, "bpftrace");
        if let Some(output_path) = command
            .args
            .windows(2)
            .find(|pair| pair[0] == "-o")
            .map(|pair| &pair[1])
        {
            std::fs::write(
                output_path,
                "@offcpu[\n    55 kernel_wait+12 ([kernel.kallsyms])\n]: 1500\n@thread_offcpu[8]: 1300\n@thread_offcpu[9]: 200\n",
            )?;
        }
        if let Some(cmd_arg) = command
            .args
            .windows(2)
            .find(|pair| pair[0] == "-c")
            .map(|pair| &pair[1])
            && let Some(launcher) = cmd_arg.strip_prefix("/bin/sh ")
        {
            let status = std::process::Command::new("/bin/sh")
                .arg(launcher)
                .status()?;
            assert!(status.success(), "launcher exited with {status:?}");
        }
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

#[test]
fn rayon_metrics_are_scoped_to_instrumented_jobs_even_without_intervals() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("run");
    let script = dir.path().join("app.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
echo '{"schema_version":1,"runtime_id":"rayon:1","runtime_name":"images","unix_ns":1,"num_workers":1,"num_alive_tasks":2,"global_queue_depth":1,"workers":[{"worker":0,"total_busy_ns":0}]}' > "$HOTLAP_RUNTIME_METRICS_LOG"
"#,
    );
    let result = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--out",
        out.to_str().unwrap(),
        "--",
        script.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(result.exit_code, 0);
    let json =
        |name| serde_json::from_slice::<Value>(&std::fs::read(out.join(name)).unwrap()).unwrap();
    let summary = json("summary.json");
    let info = &summary["instrumentation"];
    assert_eq!(info["runtime"], "rayon");
    assert_eq!(info["coverage"], "selected_jobs");
    assert_eq!(info["instrumentation"], "runtime_metrics");
    assert_eq!(info["capabilities"]["runtime_wide_task_observation"], false);
    assert_eq!(json("run.json")["measurement"]["runtime"], "rayon");
    let text = std::fs::read_to_string(out.join("summary.txt")).unwrap();
    assert!(text.contains("instrumented jobs"));
    assert!(!text.contains("poll intervals"));
}

#[test]
fn rayon_scheduler_capture_preserves_raw_events_and_reports_partial_tail() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("run");
    let script = dir.path().join("scheduler.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
printf '%s\n' '{"kind":"enqueue","job_id":2}' '{"kind":"steal","job_id":2,"worker":1}' > "$HOTLAP_RAYON_SCHEDULER_LOG"
printf '{"kind":' >> "$HOTLAP_RAYON_SCHEDULER_LOG"
"#,
    );
    let output = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--out",
        out.to_str().unwrap(),
        "--",
        script.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(output.exit_code, 0, "{}", output.stderr);
    let summary: Value =
        serde_json::from_slice(&std::fs::read(out.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["instrumentation"]["runtime"], "rayon");
    assert_eq!(summary["instrumentation"]["coverage"], "scheduler_events");
    assert_eq!(summary["rayon"]["scheduler_events"]["steal"], 1);
    assert_eq!(summary["rayon"]["truncated_tail"], true);
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(out.join("run.json")).unwrap()).unwrap();
    assert_eq!(manifest["measurement"]["method"], "rayon_events");
    assert!(
        manifest["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s.ends_with("rayon-scheduler.jsonl"))
    );
}

#[test]
fn rayon_latency_and_skew_keep_unqueued_callbacks_out_of_delay() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("run");
    let script = dir.path().join("jobs.sh");
    write_executable(
        &script,
        r#"#!/bin/sh
set -eu
cat > "$HOTLAP_RAYON_LOG" <<'LOG'
{"kind":"pool","pool_id":"p","name":"images","tid":1,"unix_ns":0,"workers":2}
{"kind":"job","pool_id":"p","tid":5,"worker":0,"unix_ns":100,"label":"scan","queue_ns":10,"duration_ns":50,"external":true,"status":"completed"}
{"kind":"job","pool_id":"p","tid":5,"worker":0,"unix_ns":200,"label":"scan","queue_ns":80,"duration_ns":20,"status":"panicked"}
{"kind":"job","pool_id":"p","tid":5,"worker":0,"unix_ns":300,"label":"scan","duration_ns":60,"status":"completed"}
{"kind":"partition","pool_id":"p","tid":5,"worker":0,"split_worker":0,"unix_ns":320,"label":"scan","duration_ns":10,"items":1}
{"kind":"partition","pool_id":"p","tid":7,"worker":1,"split_worker":0,"unix_ns":400,"label":"scan","duration_ns":70,"items":24}
{"kind":"reduce","pool_id":"p","tid":7,"worker":1,"unix_ns":420,"label":"scan","duration_ns":20}
LOG
"#,
    );
    let result = hotlap::run_cli([
        "hotlap",
        "async",
        "--async-backend",
        "hstl",
        "--out",
        out.to_str().unwrap(),
        "--",
        script.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    let summary: Value =
        serde_json::from_slice(&std::fs::read(out.join("summary.json")).unwrap()).unwrap();
    let op = &summary["rayon"]["pools"]["p"]["operations"]["scan"];
    assert_eq!(op["queue_ns"]["count"], 2);
    assert_eq!(op["queue_ns"]["p95"], 80);
    assert_eq!(op["execution_ns"]["count"], 3);
    assert_eq!(op["partition_items"]["p95"], 24);
    assert_eq!(op["migrated_partitions"], 1);
    assert_eq!(op["reduction_percent"], 20.0);
    assert!(
        std::fs::read_to_string(out.join("summary.txt"))
            .unwrap()
            .contains("p95 80 ns")
    );
    assert_eq!(
        std::fs::read_to_string(out.join("stacks.rayon.queue.folded")).unwrap(),
        "p;scan 90\n"
    );
}
