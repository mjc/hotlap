use std::sync::Mutex;

use hotlap::backends::async_runtime::{
    ASYNC_TASKS_SCOPE, ASYNC_TASKS_SCOPE_NOTE, AsyncEndpoint, AsyncRuntimeKind, AsyncTaskEntry,
    AsyncTaskState, AsyncTaskSummary, TokioPrereqReport, classify_tokio_failure,
    env_enables_tokio_unstable, probe_tokio_console,
};
use hotlap::backends::{ASYNC_OS_THREADS_SCOPE, ASYNC_OS_THREADS_SCOPE_NOTE, ProfileRequest};
use hotlap::cli::{AsyncBackendChoice, Cli, PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

fn base_async_request(out_dir: std::path::PathBuf) -> ProfileRequest {
    ProfileRequest {
        kind: ProfileKind::Async,
        command: vec!["workload".to_owned()],
        out_dir,
        name: None,
        json: false,
        symbols: true,
        symbolizer: SymbolizerKind::RustAddr2line,
        frequency: 997,
        event: PerfEvent::Default,
        call_graph: PerfCallGraph::Dwarf,
        pid: None,
        tids: Vec::new(),
        threads_of_pid: None,
        duration_secs: 30,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    }
}

#[derive(Default)]
struct RecordingAsyncRunner {
    programs: Mutex<Vec<String>>,
}

impl RecordingAsyncRunner {
    fn programs(&self) -> Vec<String> {
        self.programs.lock().unwrap().clone()
    }
}

impl CommandRunner for RecordingAsyncRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.programs.lock().unwrap().push(command.program.clone());
        match (
            command.program.as_str(),
            command.args.first().map(String::as_str),
        ) {
            ("perf", Some("sched")) => {
                if let Some(pos) = command.args.iter().position(|arg| arg == "timehist") {
                    let _ = pos;
                    return Ok(CommandOutput {
                        status_code: Some(0),
                        stdout: b"time cpu task name wait time sch delay run time\n100.000000 [0000] app[42] 12.500 1.250 3.000\n".to_vec(),
                        stderr: Vec::new(),
                    });
                }
                if let Some(idx) = command
                    .args
                    .iter()
                    .position(|arg| arg == "HOTLAP_OFFCPU_TARGET_PID")
                {
                    let _ = idx;
                }
                if let Some((_, pid_path)) = command
                    .env
                    .iter()
                    .find(|(k, _)| k == "HOTLAP_OFFCPU_TARGET_PID")
                {
                    std::fs::write(pid_path, "42\n").unwrap();
                }
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            ("xctrace", Some("export")) => {
                if command.args.iter().any(|arg| arg == "--toc") {
                    return Ok(CommandOutput {
                        status_code: Some(0),
                        stdout: br#"<trace-toc><run number="1"><info><target><process type="launched" pid="42" return-exit-status="0"/></target></info></run></trace-toc>"#.to_vec(),
                        stderr: Vec::new(),
                    });
                }
                if let Some(pos) = command.args.iter().position(|arg| arg == "--output") {
                    let out = &command.args[pos + 1];
                    let xml = if out.contains("context-switch-sample") {
                        r#"<table><row><event-time>9000025</event-time><thread id="t"><tid>11</tid><process id="p"><pid>42</pid></process></thread><process ref="p"/><thread-state>Blocked</thread-state><tagged-backtrace><frame name="__ulock_wait"/><frame name="main"/></tagged-backtrace></row></table>"#
                    } else {
                        r#"<table><row><start-time>0</start-time><thread id="t"><tid>11</tid><process id="p"><pid>42</pid></process></thread><thread-state id="b">Blocked</thread-state><duration>9000000</duration><process ref="p"/></row><row><start-time>9000025</start-time><thread ref="t"/><thread-state ref="b"/><duration>100</duration><process ref="p"/></row></table>"#
                    };
                    std::fs::write(out, xml).unwrap();
                }
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            _ => Ok(CommandOutput {
                status_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
        }
    }
}

#[test]
fn async_endpoint_parses_tcp_and_unix_uris() {
    assert_eq!(
        AsyncEndpoint::parse("http://127.0.0.1:6669").unwrap(),
        AsyncEndpoint::Tcp("http://127.0.0.1:6669".to_owned())
    );
    assert_eq!(
        AsyncEndpoint::parse("127.0.0.1:6669").unwrap(),
        AsyncEndpoint::Tcp("http://127.0.0.1:6669".to_owned())
    );
    assert_eq!(
        AsyncEndpoint::parse("file://localhost/tmp/console.sock").unwrap(),
        AsyncEndpoint::UnixSocket("/tmp/console.sock".into())
    );
    assert_eq!(
        AsyncEndpoint::parse("/tmp/console.sock").unwrap(),
        AsyncEndpoint::UnixSocket("/tmp/console.sock".into())
    );
    assert!(AsyncEndpoint::parse("").is_err());
    assert!(AsyncEndpoint::parse("file://relative.sock").is_err());
    assert!(AsyncEndpoint::parse("ftp://127.0.0.1:6669").is_err());
    assert!(
        AsyncEndpoint::parse("https://127.0.0.1:6669")
            .unwrap_err()
            .contains("TLS")
    );
}

#[test]
fn detects_tokio_unstable_in_rustflags_and_encoded_rustflags() {
    assert!(env_enables_tokio_unstable(
        Some("--cfg tokio_unstable"),
        None
    ));
    assert!(env_enables_tokio_unstable(
        Some("-C opt-level=2 --cfg=tokio_unstable"),
        None
    ));
    assert!(env_enables_tokio_unstable(
        None,
        Some("--cfg\x1ftokio_unstable")
    ));
    // CARGO_ENCODED_RUSTFLAGS overrides RUSTFLAGS entirely per Cargo precedence.
    assert!(!env_enables_tokio_unstable(
        Some("--cfg tokio_unstable"),
        Some("")
    ));
    assert!(!env_enables_tokio_unstable(
        Some("--cfg tokio_unstable"),
        Some("-C\x1fopt-level=2")
    ));
    assert!(!env_enables_tokio_unstable(
        Some("--cfg tokio_stable"),
        None
    ));
    assert!(!env_enables_tokio_unstable(None, None));
}

static CARGO_HOME_LOCK: Mutex<()> = Mutex::new(());

struct ScopedCargoHome {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev_cargo_home: Option<std::ffi::OsString>,
    _tempdir: tempfile::TempDir,
}

impl ScopedCargoHome {
    fn enter() -> Self {
        let guard = CARGO_HOME_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tempdir = tempfile::tempdir().unwrap();
        let prev_cargo_home = std::env::var_os("CARGO_HOME");
        // SAFETY: CARGO_HOME_LOCK serializes CARGO_HOME mutations across tests in this binary.
        unsafe {
            std::env::set_var("CARGO_HOME", tempdir.path());
        }
        Self {
            _guard: guard,
            prev_cargo_home,
            _tempdir: tempdir,
        }
    }
}

impl Drop for ScopedCargoHome {
    fn drop(&mut self) {
        if let Some(value) = &self.prev_cargo_home {
            // SAFETY: CARGO_HOME_LOCK is held until Drop completes.
            unsafe {
                std::env::set_var("CARGO_HOME", value);
            }
        } else {
            // SAFETY: CARGO_HOME_LOCK is held until Drop completes.
            unsafe {
                std::env::remove_var("CARGO_HOME");
            }
        }
    }
}

#[test]
fn cargo_config_rustflags_ignores_comments_and_other_targets_and_walks_ancestors() {
    let _cargo_home = ScopedCargoHome::enter();
    let root = tempfile::tempdir().unwrap();
    let member = root.path().join("crates/app");
    std::fs::create_dir_all(root.path().join(".cargo")).unwrap();
    std::fs::create_dir_all(&member).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "# rustflags = [\"--cfg\", \"tokio_unstable\"]\n[target.wasm32-unknown-unknown]\nrustflags = [\"--cfg\", \"tokio_unstable\"]\n",
    )
    .unwrap();
    assert!(
        !hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(
            &member,
            Some("x86_64-unknown-linux-gnu"),
        )
    );
    assert!(
        hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(
            &member,
            Some("wasm32-unknown-unknown"),
        )
    );
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[build]\nrustflags = [\n  \"--cfg\",\n  \"tokio_unstable\",\n]\n",
    )
    .unwrap();
    assert!(
        hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(&member, None,)
    );
    // Target-specific rustflags override [build].rustflags instead of OR-ing with it.
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[build]\nrustflags = [\"--cfg\", \"tokio_unstable\"]\n[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-C\", \"opt-level=2\"]\n",
    )
    .unwrap();
    assert!(
        !hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(
            &member,
            Some("x86_64-unknown-linux-gnu"),
        )
    );
    assert!(
        hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(
            &member,
            Some("aarch64-apple-darwin"),
        )
    );
    // Parent and child rustflags arrays merge across the Cargo config hierarchy.
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[build]\nrustflags = [\"--cfg\", \"tokio_unstable\"]\n",
    )
    .unwrap();
    std::fs::create_dir_all(member.join(".cargo")).unwrap();
    std::fs::write(
        member.join(".cargo/config.toml"),
        "[build]\nrustflags = [\"-C\", \"opt-level=2\"]\n",
    )
    .unwrap();
    assert!(
        hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(&member, None)
    );
    // target.'cfg(...)' entries match against rustc --print cfg --target <triple>.
    std::fs::remove_file(member.join(".cargo/config.toml")).unwrap();
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[target.'cfg(unix)']\nrustflags = [\"--cfg\", \"tokio_unstable\"]\n",
    )
    .unwrap();
    assert!(
        hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target(
            &member,
            Some("x86_64-unknown-linux-gnu"),
        )
    );
}

#[test]
fn tokio_prereq_report_explains_missing_requirements() {
    let report = TokioPrereqReport {
        has_tokio: true,
        has_console_subscriber: false,
        tokio_unstable_enabled: false,
    };
    assert!(!report.ready_for_auto());
    let remediation = report.remediation().expect("remediation");
    assert!(remediation.contains("console-subscriber"));
    assert!(remediation.contains("tokio_unstable"));

    let ready = TokioPrereqReport {
        has_tokio: true,
        has_console_subscriber: true,
        tokio_unstable_enabled: true,
    };
    assert!(ready.ready_for_auto());
    assert_eq!(ready.remediation(), None);
}

#[test]
fn classifies_tokio_console_failures_actionably() {
    let unstable = classify_tokio_failure(
        "thread 'main' panicked: tokio_unstable required",
        "http://127.0.0.1:6669",
        false,
    );
    assert!(unstable.contains("RUSTFLAGS=\"--cfg tokio_unstable\""));

    let timeout = classify_tokio_failure("", "file://localhost/tmp/c.sock", true);
    assert!(timeout.contains("timed out"));
    assert!(timeout.contains("console_subscriber::init()"));

    let proto =
        classify_tokio_failure("tonic status Unimplemented", "http://127.0.0.1:6669", false);
    assert!(proto.contains("console-api"));

    let transport = classify_tokio_failure("transport error", "http://127.0.0.1:53504", false);
    assert!(transport.contains("RUSTFLAGS=\"--cfg tokio_unstable\""));
    assert!(transport.contains("console_subscriber::init()"));
}

fn test_summary() -> AsyncTaskSummary {
    AsyncTaskSummary {
        runtime: AsyncRuntimeKind::Tokio,
        source: "console_subscriber".to_owned(),
        scope: ASYNC_TASKS_SCOPE.to_owned(),
        unit: "nanoseconds".to_owned(),
        scope_note: ASYNC_TASKS_SCOPE_NOTE.to_owned(),
        endpoint: Some("file://localhost/tmp/console.sock".to_owned()),
        capture_window_ms: Some(1500),
        updates_received: 5,
        dropped_events: 0,
        total_tasks_observed: 0,
        active_tasks: 0,
        completed_tasks: 0,
        tasks: Vec::new(),
        resources: Vec::new(),
        warnings: Vec::new(),
        diagnostics: Vec::new(),
        extra: std::collections::BTreeMap::new(),
    }
}

#[test]
fn async_task_summary_sorts_deterministically_and_emits_lint_warnings() {
    let mut summary = test_summary();
    summary.tasks = vec![
        AsyncTaskEntry {
            id: 1,
            name: Some("fast_oneshot".to_owned()),
            state: AsyncTaskState::Completed,
            polls: 1,
            busy_ns: 1_000,
            wakes: 0,
            self_wakes: 0,
            ..AsyncTaskEntry::default()
        },
        AsyncTaskEntry {
            id: 2,
            name: Some("spin_loop".to_owned()),
            spawn_location: Some("src/main.rs:42:5".to_owned()),
            state: AsyncTaskState::Running,
            polls: 200,
            busy_ns: 50_000_000,
            scheduled_ns: 10_000_000,
            idle_ns: 5_000,
            wakes: 100,
            self_wakes: 80,
            ..AsyncTaskEntry::default()
        },
    ];

    summary.finalize();
    assert_eq!(summary.total_tasks_observed, 2);
    assert_eq!(summary.active_tasks, 1);
    assert_eq!(summary.completed_tasks, 1);
    assert_eq!(summary.tasks[0].id, 2);
    assert!(
        summary
            .warnings
            .iter()
            .any(|w| w.code == "self_wakes" && w.task_id == Some(2))
    );
    assert!(
        summary
            .warnings
            .iter()
            .any(|w| w.code == "never_yielded" && w.task_id == Some(1))
    );

    let text = summary.text();
    assert!(text.contains("runtime: tokio"));
    assert!(text.contains("scope: tasks"));
    assert!(text.contains("spin_loop"));
    assert!(text.contains("at src/main.rs:42:5"));
    assert!(text.contains("[self_wakes]"));
}

#[test]
fn console_fields_cannot_insert_terminal_controls_or_report_lines() {
    let mut summary = test_summary();
    summary.tasks.push(AsyncTaskEntry {
        name: Some("bad\u{1b}[2J\nforged".into()),
        spawn_location: Some("src/\rfile.rs".into()),
        busy_ns: 1,
        wakes: 1,
        self_wakes: 1,
        ..AsyncTaskEntry::default()
    });
    summary.finalize();
    for output in [summary.text(), summary.folded_busy_stacks()] {
        assert!(!output.contains(['\u{1b}', '\r']));
        assert!(!output.contains("\nforged"));
        assert!(output.contains("bad [2J forged"));
    }
    assert_eq!(
        serde_json::to_value(summary).unwrap()["tasks"][0]["name"],
        "bad\u{1b}[2J\nforged"
    );
}

#[test]
fn cli_accepts_async_backend_and_console_addr_without_command() {
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-backend",
        "tokio-console",
        "--tokio-console-addr",
        "http://127.0.0.1:6669",
        "--duration-secs",
        "5",
    ]);
    let invocation = cli.command.profile_invocation().expect("invocation");
    assert_eq!(invocation.kind, ProfileKind::Async);
    assert_eq!(
        invocation.async_backend,
        Some(AsyncBackendChoice::TokioConsole)
    );
    assert_eq!(
        invocation.tokio_console_addr.as_deref(),
        Some("http://127.0.0.1:6669")
    );
    assert!(invocation.symbols);
    assert_eq!(invocation.command, [] as [std::string::String; 0]);
}

#[test]
fn cli_rejects_async_flags_on_non_async_kind_and_conflicting_options() {
    let runner = RecordingAsyncRunner::default();
    let cpu_cli = Cli::parse_from([
        "hotlap",
        "cpu",
        "--async-backend",
        "os-threads",
        "--",
        "true",
    ]);
    let error = hotlap::run_parsed_cli_with_runner_on_platform(cpu_cli, &runner, "linux")
        .expect_err("async flag on cpu must fail");
    assert!(error.to_string().contains("--async-backend"));

    let conflict_cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-backend",
        "os-threads",
        "--tokio-console-addr",
        "http://127.0.0.1:6669",
    ]);
    let error = hotlap::run_parsed_cli_with_runner_on_platform(conflict_cli, &runner, "linux")
        .expect_err("conflicting async options must fail");
    assert!(error.to_string().contains("--tokio-console-addr"));

    let uds_launch = Cli::parse_from([
        "hotlap",
        "async",
        "--tokio-console-addr",
        "file://localhost/tmp/console.sock",
        "--",
        "true",
    ]);
    let error = hotlap::run_parsed_cli_with_runner_on_platform(uds_launch, &runner, "linux")
        .expect_err("unix socket launch must fail");
    assert!(error.to_string().contains("attach mode only"));

    let bad_uri = Cli::parse_from([
        "hotlap",
        "async",
        "--tokio-console-addr",
        "https://127.0.0.1:6669",
    ]);
    let error = hotlap::run_parsed_cli_with_runner_on_platform(bad_uri, &runner, "linux")
        .expect_err("https attach must fail");
    assert!(error.to_string().contains("TLS"));
    assert_eq!(runner.programs(), [] as [std::string::String; 0]);
}

fn run_isolated_without_tokio_console_bind(test_name: &str) -> bool {
    if std::env::var_os("HOTLAP_TEST_NO_TOKIO_BIND").is_some() {
        return false;
    }
    let exe = std::env::current_exe().expect("current test exe");
    let status = std::process::Command::new(exe)
        .args(["--exact", test_name, "--nocapture"])
        .env("HOTLAP_TEST_NO_TOKIO_BIND", "1")
        .env_remove("TOKIO_CONSOLE_BIND")
        .status()
        .expect("spawn isolated test");
    assert!(status.success(), "isolated test {test_name} failed");
    true
}

#[test]
fn linux_async_auto_falls_back_with_os_threads_scope_and_fallback_reason() {
    if std::env::var_os("TOKIO_CONSOLE_BIND").is_some()
        && run_isolated_without_tokio_console_bind(
            "linux_async_auto_falls_back_with_os_threads_scope_and_fallback_reason",
        )
    {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let out = root.path().join("async-linux");
    let runner = RecordingAsyncRunner::default();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--out",
        out.to_str().unwrap(),
        "--",
        "true",
    ]);
    hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "linux").expect("run cli");

    let run_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("run.json")).unwrap()).unwrap();
    assert_eq!(run_json["actual_backend"], "offcpu");
    assert!(
        run_json["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("OS worker-thread profiling")
    );
    assert_eq!(run_json["requested_controls"]["symbols"], true);

    let summary_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary_json["scope"], ASYNC_OS_THREADS_SCOPE);
    assert_eq!(summary_json["scope_note"], ASYNC_OS_THREADS_SCOPE_NOTE);

    let summary_txt = std::fs::read_to_string(out.join("summary.txt")).unwrap();
    assert!(summary_txt.contains("scope: os_threads"));
}

#[test]
fn macos_async_auto_falls_back_with_os_threads_scope_and_fallback_reason() {
    if std::env::var_os("TOKIO_CONSOLE_BIND").is_some()
        && run_isolated_without_tokio_console_bind(
            "macos_async_auto_falls_back_with_os_threads_scope_and_fallback_reason",
        )
    {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let out = root.path().join("async-macos");
    let runner = RecordingAsyncRunner::default();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--out",
        out.to_str().unwrap(),
        "--",
        "true",
    ]);
    hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos").expect("run cli");

    let run_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("run.json")).unwrap()).unwrap();
    assert_eq!(run_json["actual_backend"], "macos_xctrace");
    assert!(
        run_json["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("OS worker-thread profiling")
    );

    let summary_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary_json["scope"], ASYNC_OS_THREADS_SCOPE);
    assert_eq!(summary_json["scope_note"], ASYNC_OS_THREADS_SCOPE_NOTE);

    let summary_txt = std::fs::read_to_string(out.join("summary.txt")).unwrap();
    assert!(summary_txt.contains("scope: os_threads"));
}

#[test]
fn probe_reports_unavailable_when_feature_disabled() {
    let request = base_async_request(std::path::PathBuf::from("unused"));
    #[cfg(not(feature = "tokio-console"))]
    {
        match probe_tokio_console(&request) {
            hotlap::backends::async_runtime::AsyncProbeResult::Unavailable {
                reason,
                remediation,
            } => {
                assert!(reason.contains("tokio-console"));
                assert!(remediation.contains("--features tokio-console"));
            }
            hotlap::backends::async_runtime::AsyncProbeResult::Available { .. } => {
                panic!("expected unavailable without feature")
            }
        }
    }
    #[cfg(feature = "tokio-console")]
    {
        let _ = probe_tokio_console(&request);
    }
}

#[cfg(not(feature = "tokio-console"))]
#[test]
fn explicit_tokio_console_backend_explains_missing_feature() {
    let runner = RecordingAsyncRunner::default();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-backend",
        "tokio-console",
        "--",
        "true",
    ]);
    let error = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "linux")
        .expect_err("explicit tokio-console must fail without feature");
    assert!(error.to_string().contains("--features tokio-console"));
    assert_eq!(runner.programs(), [] as [std::string::String; 0]);
}

#[test]
fn plumbing_summarize_replays_saved_task_summary() {
    let root = tempfile::tempdir().unwrap();
    let mut summary = AsyncTaskSummary {
        runtime: AsyncRuntimeKind::Tokio,
        source: "console_subscriber".to_owned(),
        scope: ASYNC_TASKS_SCOPE.to_owned(),
        unit: "nanoseconds".to_owned(),
        scope_note: ASYNC_TASKS_SCOPE_NOTE.to_owned(),
        endpoint: Some("http://127.0.0.1:6669".to_owned()),
        capture_window_ms: Some(500),
        updates_received: 2,
        dropped_events: 0,
        total_tasks_observed: 0,
        active_tasks: 0,
        completed_tasks: 0,
        tasks: vec![AsyncTaskEntry {
            id: 42,
            name: Some("db_query".to_owned()),
            state: AsyncTaskState::Idle,
            polls: 4,
            busy_ns: 2_000_000,
            scheduled_ns: 500_000,
            idle_ns: 10_000_000,
            total_ns: 12_500_000,
            wakes: 3,
            self_wakes: 0,
            ..AsyncTaskEntry::default()
        }],
        resources: Vec::new(),
        warnings: Vec::new(),
        diagnostics: Vec::new(),
        extra: std::collections::BTreeMap::new(),
    };
    summary.finalize();
    std::fs::write(root.path().join("summary.txt"), summary.text()).unwrap();
    std::fs::write(
        root.path().join("summary.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .unwrap();

    let runner = RecordingAsyncRunner::default();
    let text_cli = Cli::parse_from([
        "hotlap",
        "plumbing",
        "summarize",
        root.path().to_str().unwrap(),
    ]);
    let text_out = hotlap::run_parsed_cli_with_runner(text_cli, &runner).unwrap();
    assert!(text_out.stdout.contains("db_query"));
    assert!(text_out.stdout.contains("scope: tasks"));

    let json_cli = Cli::parse_from([
        "hotlap",
        "plumbing",
        "summarize",
        "--json",
        root.path().to_str().unwrap(),
    ]);
    let json_out = hotlap::run_parsed_cli_with_runner(json_cli, &runner).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json_out.stdout).unwrap();
    assert_eq!(parsed["runtime"], "tokio");
    assert_eq!(parsed["scope"], "tasks");
    assert_eq!(parsed["tasks"][0]["name"], "db_query");
}

#[test]
fn block_on_root_task_excludes_unreliable_scheduled_time_from_ranking() {
    let mut block_on_fields = std::collections::BTreeMap::new();
    block_on_fields.insert("kind".to_owned(), "block_on".to_owned());

    let mut summary = AsyncTaskSummary {
        runtime: AsyncRuntimeKind::Tokio,
        source: "console_subscriber".to_owned(),
        scope: ASYNC_TASKS_SCOPE.to_owned(),
        unit: "nanoseconds".to_owned(),
        scope_note: ASYNC_TASKS_SCOPE_NOTE.to_owned(),
        endpoint: Some("http://127.0.0.1:6669".to_owned()),
        capture_window_ms: Some(3000),
        updates_received: 4,
        dropped_events: 0,
        total_tasks_observed: 0,
        active_tasks: 0,
        completed_tasks: 0,
        tasks: vec![
            AsyncTaskEntry {
                id: 6,
                spawn_location: Some("src/main.rs:36:13".to_owned()),
                state: AsyncTaskState::Idle,
                polls: 5,
                busy_ns: 162_916,
                scheduled_ns: 2_365_862_542,
                idle_ns: 635_523_959,
                wakes: 0,
                fields: block_on_fields,
                ..AsyncTaskEntry::default()
            },
            AsyncTaskEntry {
                id: 9,
                name: Some("blocking_poll_task".to_owned()),
                spawn_location: Some("src/main.rs:45:18".to_owned()),
                state: AsyncTaskState::Completed,
                polls: 9,
                busy_ns: 1_017_479_916,
                scheduled_ns: 84_707,
                idle_ns: 732_436_044,
                wakes: 7,
                ..AsyncTaskEntry::default()
            },
        ],
        resources: Vec::new(),
        warnings: Vec::new(),
        diagnostics: Vec::new(),
        extra: std::collections::BTreeMap::new(),
    };
    summary.finalize();
    assert_eq!(summary.tasks[0].id, 9);
    assert_eq!(summary.tasks[1].id, 6);
    assert!(summary.tasks[1].has_unreliable_scheduled_time());
    assert!(!summary.tasks[0].has_unreliable_scheduled_time());
    assert!(
        summary
            .diagnostics
            .iter()
            .any(|d| d.contains("ParkThread waker"))
    );
    let text = summary.text();
    assert!(text.contains("(includes idle; no task waker)"));
    // Duplicate `at <location>` must not appear for unnamed block_on task.
    assert_eq!(text.matches("src/main.rs:36:13").count(), 1);

    let busy_folded = summary.folded_busy_stacks();
    assert!(
        busy_folded.contains("tokio;completed;src/main.rs:45:18;blocking_poll_task 1017479916")
    );
    assert!(busy_folded.contains("tokio;idle;src/main.rs:36:13 162916"));
    let sched_folded = summary.folded_scheduled_stacks();
    assert!(sched_folded.contains("blocking_poll_task 84707"));
    // Unreliable block_on scheduled_ns must be excluded from the scheduled flamegraph lane.
    assert!(!sched_folded.contains("src/main.rs:36:13"));
}

#[test]
fn cargo_async_tokio_console_addr_attaches_without_building() {
    let cargo_cli = <hotlap::cargo_cli::CargoCli as clap::Parser>::try_parse_from([
        "cargo",
        "hotlap",
        "async",
        "--tokio-console-addr",
        "http://127.0.0.1:6669",
    ])
    .expect("parse cargo hotlap async attach");
    let cmd = cargo_cli.command.hotlap_command();
    let runner = RecordingAsyncRunner::default();
    let invocation = cmd
        .into_profile_invocation(&runner)
        .expect("attach invocation");
    assert_eq!(invocation.kind, ProfileKind::Async);
    assert_eq!(invocation.command, [] as [std::string::String; 0]);
    assert_eq!(
        invocation.tokio_console_addr.as_deref(),
        Some("http://127.0.0.1:6669")
    );
    assert_eq!(runner.programs(), [] as [std::string::String; 0]);
}

#[test]
fn resource_json_omits_unmeasured_busy_ns() {
    let res = hotlap::backends::async_runtime::AsyncResourceSummary {
        id: 1,
        kind: "timer".to_owned(),
        concrete_type: None,
        location: None,
        total_ops: 5,
        busy_ns: None,
    };
    let value: serde_json::Value = serde_json::to_value(res).unwrap();
    assert!(value.get("busy_ns").is_none());
    assert_eq!(value["total_ops"], 5);
}

#[test]
fn async_endpoint_flag_aliases_tokio_console_addr() {
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--async-endpoint",
        "http://127.0.0.1:6669",
    ]);
    let invocation = cli
        .command
        .profile_invocation()
        .expect("profile invocation");
    assert_eq!(
        invocation.tokio_console_addr.as_deref(),
        Some("http://127.0.0.1:6669")
    );
    let collectors = hotlap::backends::async_collectors();
    let has_tokio_console = collectors
        .iter()
        .any(|c| c.backend_choice() == hotlap::cli::AsyncBackendChoice::TokioConsole);
    let has_hstl = collectors
        .iter()
        .any(|c| c.backend_choice() == hotlap::cli::AsyncBackendChoice::Hstl);
    assert!(has_hstl);
    assert_eq!(has_tokio_console, cfg!(feature = "tokio-console"));
}

#[test]
fn with_os_threads_rejects_non_async_and_missing_command() {
    let runner = RecordingAsyncRunner::default();
    let cpu = Cli::parse_from(["hotlap", "cpu", "--with-os-threads", "--", "true"]);
    let err = hotlap::run_parsed_cli_with_runner_on_platform(cpu, &runner, "linux")
        .expect_err("cpu --with-os-threads must fail");
    assert!(err.to_string().contains("--with-os-threads"));

    let attach = Cli::parse_from([
        "hotlap",
        "async",
        "--with-os-threads",
        "--async-endpoint",
        "http://127.0.0.1:6669",
    ]);
    let err = hotlap::run_parsed_cli_with_runner_on_platform(attach, &runner, "linux")
        .expect_err("attach --with-os-threads must fail");
    assert!(err.to_string().contains("requires a workload command"));
    assert_eq!(runner.programs(), [] as [std::string::String; 0]);
}

#[test]
fn cargo_async_with_target_and_tokio_console_addr_does_not_skip_build() {
    let cargo_cli = <hotlap::cargo_cli::CargoCli as clap::Parser>::try_parse_from([
        "cargo",
        "hotlap",
        "async",
        "--target",
        "aarch64-apple-darwin",
        "--tokio-console-addr",
        "http://127.0.0.1:6669",
    ])
    .expect("parse cargo hotlap async with target");
    let cmd = cargo_cli.command.hotlap_command();
    let runner = RecordingAsyncRunner::default();
    let err = cmd
        .into_profile_invocation(&runner)
        .expect_err("explicit --target must not silently attach without building");
    assert_ne!(err.to_string(), "");
}

#[test]
fn quoted_target_rustflags_select_the_active_triple() {
    use hotlap::backends::async_runtime::config_enables_tokio_unstable_for_target;
    let _cargo_home = ScopedCargoHome::enter();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".cargo")).unwrap();
    for quote in ["'", "\""] {
        std::fs::write(
            root.path().join(".cargo/config.toml"),
            format!("[target.{quote}x86_64-unknown-linux-gnu{quote}]\nrustflags = [\"--cfg\", \"tokio_unstable\"]"),
        ).unwrap();
        assert!(config_enables_tokio_unstable_for_target(
            root.path(),
            Some("x86_64-unknown-linux-gnu")
        ));
        assert!(!config_enables_tokio_unstable_for_target(
            root.path(),
            Some("aarch64-apple-darwin")
        ));
    }
}

#[test]
fn analyze_selects_one_task_lane_and_preserves_frame_names() {
    use hotlap::flamegraph::{
        BuiltinFlamegraphRenderer, MultiLaneFlamegraphRequest, render::FlamegraphLane,
    };
    let root = tempfile::tempdir().unwrap();
    let mut summary = test_summary();
    summary.tasks.push(AsyncTaskEntry {
        name: Some("fetch;a 42".to_owned()),
        busy_ns: 120,
        scheduled_ns: 30,
        ..AsyncTaskEntry::default()
    });
    let lanes = [
        ("tasks_busy", summary.folded_busy_stacks()),
        ("tasks_scheduled", summary.folded_scheduled_stacks()),
    ]
    .into_iter()
    .map(|(id, folded_stacks)| FlamegraphLane {
        id: id.into(),
        title: id.into(),
        scope: id.into(),
        unit: "nanoseconds".into(),
        count_name: "ns".into(),
        folded_stacks,
    })
    .collect();
    BuiltinFlamegraphRenderer
        .render_lanes(&MultiLaneFlamegraphRequest {
            title: "tasks".into(),
            subtitle: None,
            lanes,
            output: root.path().join("flamegraph.svg"),
        })
        .unwrap();
    let dir = root.path().to_str().unwrap();
    let err = hotlap::run_cli(["hotlap", "analyze", dir])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--lane") && err.contains("tasks_busy"),
        "{err}"
    );
    for (id, total) in [("tasks_busy", 120), ("tasks_scheduled", 30)] {
        let output = hotlap::run_cli(["hotlap", "analyze", dir, "--lane", id, "--json"]).unwrap();
        let json: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(json["total_samples"], total);
        assert!(output.stdout.contains("fetch;a 42"), "{}", output.stdout);
    }
    assert!(hotlap::run_cli(["hotlap", "analyze", dir, "--lane", "missing"]).is_err());
}

#[cfg(feature = "tokio-console")]
#[test]
fn dual_linux_uses_bpftrace_by_default_and_accepts_an_explicit_override() {
    for method in [None, Some("bpftrace"), Some("perf-sched")] {
        let mut args = vec![
            "hotlap",
            "async",
            "--with-os-threads",
            "--async-backend",
            "tokio-console",
        ];
        if let Some(method) = method {
            args.extend(["--offcpu-method", method]);
        }
        // Stop after recorder selection, before launching a workload.
        args.extend(["--async-endpoint", "http://127.0.0.1:0", "--", "workload"]);
        let runner = RecordingAsyncRunner::default();
        let error =
            hotlap::run_parsed_cli_with_runner_on_platform(Cli::parse_from(args), &runner, "linux")
                .unwrap_err()
                .to_string();
        if method == Some("perf-sched") {
            assert!(error.contains("no folded stacks"), "{error}");
            assert_eq!(runner.programs(), [] as [&str; 0]);
        } else {
            assert!(error.contains("nonzero"), "{error}");
            assert_eq!(runner.programs(), ["bpftrace"]);
        }
    }
}

#[cfg(feature = "tokio-console")]
#[test]
fn dual_rejects_an_occupied_hostname_before_starting_recorders() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://localhost:{}", listener.local_addr().unwrap().port());
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--with-os-threads",
        "--async-endpoint",
        &endpoint,
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "workload",
    ]);
    let runner = RecordingAsyncRunner::default();
    let error = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos")
        .unwrap_err()
        .to_string();
    assert!(error.contains("already"), "{error}");
    assert_eq!(runner.programs(), [] as [&str; 0]);
}

#[cfg(feature = "tokio-console")]
#[test]
fn dual_os_setup_failure_stops_the_waiting_collector() {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::parse_from([
        "hotlap",
        "async",
        "--with-os-threads",
        "--frequency",
        "998",
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "workload",
    ]);
    let runner = RecordingAsyncRunner::default();
    let start = std::time::Instant::now();
    let error = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos")
        .unwrap_err()
        .to_string();
    assert!(error.contains("--frequency"), "{error}");
    assert!(start.elapsed() < std::time::Duration::from_secs(3));
}
