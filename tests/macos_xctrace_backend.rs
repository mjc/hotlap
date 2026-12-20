use clap::Parser as _;
use std::sync::Mutex;

use hotlap::backends::macos_xctrace::{MacosXctraceBackend, build_xctrace_export_cpu_command};
use hotlap::backends::{ProfileRequest, ProfilerBackend};
use hotlap::cli::{PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

fn default_request(out_dir: std::path::PathBuf) -> ProfileRequest {
    let cli = hotlap::cli::Cli::try_parse_from(["hotlap", "cpu", "--", "workload"]).unwrap();
    let invocation = cli.command.profile_invocation().unwrap();
    ProfileRequest {
        kind: invocation.kind,
        command: invocation.command,
        out_dir,
        name: invocation.name,
        json: invocation.json,
        symbols: invocation.symbols,
        symbolizer: invocation.symbolizer,
        frequency: invocation.frequency,
        event: invocation.event,
        call_graph: invocation.call_graph,
        pid: invocation.pid,
        tids: invocation.tids,
        threads_of_pid: invocation.threads_of_pid,
        duration_secs: invocation.duration_secs,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    }
}

fn assert_rejected_before_invocation(change: impl FnOnce(&mut ProfileRequest), setting: &str) {
    let root = tempfile::tempdir().unwrap();
    let mut request = default_request(root.path().join("reused-run"));
    let layout = hotlap::artifacts::ArtifactLayout::new(request.out_dir.clone());
    std::fs::create_dir_all(layout.root()).unwrap();
    let stale = [
        layout.run_json(),
        layout.summary_json(),
        layout.raw_profile("xctrace.xml"),
    ];
    for path in &stale {
        std::fs::write(path, "old success").unwrap();
    }
    change(&mut request);
    let runner = RecordingXctraceRunner::default();
    let error = MacosXctraceBackend::new(&runner)
        .profile(&request)
        .unwrap_err();
    assert!(error.to_string().contains(setting), "{error}");
    assert!(
        runner.programs().is_empty(),
        "invoked tools before validating {setting}"
    );
    assert!(
        stale.iter().all(|path| path.exists()),
        "wiped existing output directory after rejecting {setting}"
    );
}

#[test]
fn rejects_custom_frequency_before_invocation() {
    for frequency in [0, 100, 1000] {
        assert_rejected_before_invocation(|request| request.frequency = frequency, "frequency");
    }
}

#[test]
fn rejects_custom_events_before_invocation() {
    for event in [PerfEvent::CpuClock, PerfEvent::TaskClock, PerfEvent::Cycles] {
        assert_rejected_before_invocation(|request| request.event = event, "event");
    }
}

#[test]
fn rejects_custom_call_graph_before_invocation() {
    assert_rejected_before_invocation(
        |request| request.call_graph = PerfCallGraph::Fp,
        "call-graph",
    );
}

#[test]
fn rejects_disabled_symbols_before_invocation() {
    assert_rejected_before_invocation(|request| request.symbols = false, "symbols");
}

#[test]
fn rejects_custom_symbolizer_before_invocation() {
    assert_rejected_before_invocation(
        |request| request.symbolizer = SymbolizerKind::Addr2line,
        "symbolizer",
    );
}

#[test]
fn rejects_custom_duration_before_invocation() {
    assert_rejected_before_invocation(|request| request.duration_secs = 10, "duration");
}

#[test]
fn rejects_offcpu_method_before_invocation() {
    assert_rejected_before_invocation(
        |request| {
            request.offcpu_method = Some(hotlap::backends::offcpu::OffcpuMethod::PerfSched);
        },
        "offcpu",
    );
}

#[test]
fn rejects_memory_before_invocation() {
    assert_rejected_before_invocation(|request| request.kind = ProfileKind::Memory, "heap");
}

#[test]
fn xctrace_export_selects_only_cpu_sampling_tables() {
    let command = build_xctrace_export_cpu_command(
        std::path::Path::new("run.trace"),
        std::path::Path::new("cpu.xml"),
    );
    let xpath = command
        .args
        .windows(2)
        .find(|args| args[0] == "--xpath")
        .unwrap();
    assert_eq!(
        xpath[1],
        "//table[@schema=\"cpu-profile\" or @schema=\"time-profile\"]"
    );
}

#[test]
fn macos_xctrace_backend_writes_cpu_summary_artifacts() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("xctrace");
    let runner = RecordingXctraceRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Cpu,
        command: vec!["target/release/app".to_string(), "--serve".to_string()],
        out_dir: out,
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
        duration_secs: 3600,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    };

    let result = MacosXctraceBackend::new(&runner)
        .profile(&request)
        .expect("xctrace profile");

    assert!(result.layout.raw_profile("xctrace.trace").is_dir());
    assert!(result.layout.raw_profile("xctrace.xml").is_file());
    let text = std::fs::read_to_string(result.layout.summary_txt()).unwrap();
    assert!(
        text.contains("xctrace rows: 2")
            && text.contains("app::main")
            && text.contains("tokio::park")
    );
    assert!(!text.contains("unrelated"));
    let summary_raw = std::fs::read_to_string(result.layout.summary_json()).unwrap();
    assert!(
        summary_raw.ends_with('\n'),
        "cpu summary.json missing trailing newline"
    );
    let summary_json: serde_json::Value = serde_json::from_str(&summary_raw).expect("summary json");
    assert_eq!(summary_json["rows"].as_array().expect("rows").len(), 2);
    assert_eq!(summary_json["total_weight"], 15.5);
    assert_eq!(summary_json["weight_unit"], "nanoseconds");
    assert_eq!(runner.programs(), vec!["xctrace"; 3]);
    assert_eq!(
        result.manifest.actual_backend,
        hotlap::manifest::BackendName::MacosXctrace
    );
}

#[test]
fn default_cli_request_replays_captured_xcode_cpu_profile() {
    let root = tempfile::tempdir().unwrap();
    let request = default_request(root.path().join("native-replay"));
    let runner = RecordingXctraceRunner {
        native_export: true,
        ..RecordingXctraceRunner::default()
    };
    let result = MacosXctraceBackend::new(&runner).profile(&request).unwrap();
    let summary: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(result.layout.summary_json()).unwrap())
            .unwrap();
    assert_eq!(summary["rows"].as_array().unwrap().len(), 4);
    assert_eq!(summary["weight_unit"], "cycles");
    assert_eq!(summary["total_weight"], 2_024_198.0);
    let commands = runner.commands.lock().unwrap();
    let record = &commands[0];
    assert!(
        record.capture_output,
        "default profiles retain recorder output"
    );
    assert!(
        record
            .args
            .ends_with(&["--launch".into(), "--".into(), "workload".into()])
    );
    assert_eq!(summary["total_count"], 2_024_198);
    assert_eq!(summary["top_stacks"][0]["stack"], "start;main;hot_loop");
    assert_eq!(summary["profile"]["threads"][0]["tid"], 3_199_470);
    assert_eq!(
        summary["profile"]["threads"][0]["cpus"],
        serde_json::json!([1, 2, 6])
    );
    assert_eq!(summary["profile"]["timeline"]["duration_ns"], 3_890_708);
    assert_eq!(summary["profile"]["timeline"]["buckets"][0]["samples"], 4);
    assert_eq!(summary["profile"]["weighted_samples"], 2_024_198);
    assert!(
        record
            .args
            .windows(2)
            .any(|args| args == ["--template", "CPU Profiler"])
    );
    assert_eq!(commands.len(), 3);
}

#[test]
fn manifest_reports_xctrace_measurement_instead_of_perf_defaults() {
    for (native_export, weight_unit) in [(false, "nanoseconds"), (true, "cycles")] {
        let root = tempfile::tempdir().unwrap();
        let request = default_request(root.path().join("measurement"));
        let runner = RecordingXctraceRunner {
            native_export,
            ..RecordingXctraceRunner::default()
        };
        let result = MacosXctraceBackend::new(&runner).profile(&request).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(result.layout.run_json()).unwrap()).unwrap();
        for field in ["sample_frequency", "sample_event", "call_graph", "symbols"] {
            assert!(
                manifest.get(field).is_none(),
                "claimed actual {field}: {manifest}"
            );
        }
        assert_eq!(
            manifest["requested_controls"],
            serde_json::json!({
                "frequency": 997,
                "event": "default",
                "call_graph": "dwarf",
                "symbols": true,
                "symbolizer": "rust-addr2line",
                "duration_secs": 3600
            })
        );
        assert_eq!(
            manifest["measurement"],
            serde_json::json!({
                "source": "xctrace",
                "template": "CPU Profiler",
                "weight_unit": weight_unit
            })
        );
        assert!(manifest["duration_secs"].is_null());
    }
}

#[derive(Default)]
struct RecordingXctraceRunner {
    commands: Mutex<Vec<CommandSpec>>,
    native_export: bool,
    xml: Option<&'static str>,
    switch_xml: Option<&'static str>,
}

impl RecordingXctraceRunner {
    fn programs(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .map(|command| command.program.clone())
            .collect()
    }
}

impl CommandRunner for RecordingXctraceRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        if command.args == ["--version"] {
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"xctrace fake version\n".to_vec(),
                stderr: Vec::new(),
            });
        }
        match command.args.first().map(String::as_str) {
            Some("record") => {
                let trace_path = command
                    .args
                    .windows(2)
                    .find(|window| window[0] == "--output")
                    .map(|window| window[1].as_str())
                    .expect("trace output");
                std::fs::create_dir_all(trace_path)?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            Some("export") if command.args.contains(&"--toc".to_owned()) => {
                let pid = if self.native_export { 7 } else { 42 };
                Ok(CommandOutput {status_code:Some(0),stdout:format!(r#"<trace-toc><run><info><target><process type="launched" pid="{pid}" return-exit-status="0"/></target></info><processes><process pid="99"/></processes></run></trace-toc>"#).into_bytes(),stderr:vec![]})
            }
            Some("export") => {
                let xml_path = command
                    .args
                    .windows(2)
                    .find(|window| window[0] == "--output")
                    .map(|window| window[1].as_str())
                    .expect("xml output");
                let is_switch_sample = command
                    .args
                    .windows(2)
                    .any(|w| w[0] == "--xpath" && w[1].contains("context-switch-sample"));
                let content = if is_switch_sample {
                    if let Some(switch_xml) = self.switch_xml {
                        switch_xml
                    } else {
                        return Ok(CommandOutput {
                            status_code: Some(1),
                            stdout: Vec::new(),
                            stderr: b"missing context-switch-sample".to_vec(),
                        });
                    }
                } else if let Some(xml) = self.xml {
                    xml
                } else if self.native_export {
                    include_str!("fixtures/xctrace/cpu-profile-xcode27.xml")
                } else {
                    r#"<table><row><process pid="42"/><symbol>app::main</symbol><weight>12.5</weight></row><row><process pid="42"/><symbol>tokio::park</symbol><weight>3</weight></row><row><process pid="99"/><symbol>unrelated</symbol><weight>500</weight></row></table>"#
                };
                std::fs::write(xml_path, content)?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            _ => panic!("unexpected command: {command:?}"),
        }
    }
}

#[test]
fn attaches_by_pid_and_renders_native_weighted_stacks() {
    let root = tempfile::tempdir().unwrap();
    let mut request = default_request(root.path().join("attached"));
    request.command.clear();
    request.pid = Some(7);
    request.duration_secs = 3;
    let runner = RecordingXctraceRunner {
        native_export: true,
        ..Default::default()
    };
    let result = MacosXctraceBackend::new(&runner).profile(&request).unwrap();
    let commands = runner.commands.lock().unwrap();
    let args = &commands[0].args;
    assert!(args.windows(2).any(|w| w == ["--attach", "7"]));
    assert!(args.windows(2).any(|w| w == ["--time-limit", "3s"]));
    assert!(!args.iter().any(|arg| arg == "--launch"));
    assert_eq!(result.manifest.record_target, "process");
    assert_eq!(result.manifest.duration_secs, Some(3));
    assert_eq!(
        std::fs::read_to_string(result.layout.command_txt()).unwrap(),
        "pid:7\n"
    );
    assert!(
        result
            .manifest
            .artifacts
            .contains(&result.layout.stacks_folded())
    );
    assert!(
        result
            .manifest
            .artifacts
            .contains(&result.layout.flamegraph_svg())
    );
    let folded = std::fs::read_to_string(result.layout.stacks_folded()).unwrap();
    assert!(
        folded
            .lines()
            .any(|line| line == "start;main;hot_loop 1519988")
    );
    let svg = std::fs::read_to_string(result.layout.flamegraph_svg()).unwrap();
    assert!(svg.contains("cycles"));
    let profile = hotlap::flamegraph::analysis::parse_flamegraph(&svg).unwrap();
    assert_eq!(profile.total_samples, 2_024_198);
}

#[test]
fn rejects_ambiguous_or_invalid_attachment() {
    assert_rejected_before_invocation(|r| r.pid = Some(7), "attach");
    assert_rejected_before_invocation(
        |r| {
            r.pid = Some(0);
            r.command.clear();
        },
        "PID",
    );
    assert_rejected_before_invocation(
        |r| {
            r.pid = Some(7);
            r.command.clear();
            r.duration_secs = 0;
        },
        "duration",
    );
    assert_rejected_before_invocation(
        |r| {
            r.tids.push(7);
            r.command.clear();
        },
        "thread",
    );
}

fn system_trace(kind: &str, schema: &str, xml: &'static str) -> Result<serde_json::Value, String> {
    let root = tempfile::tempdir().unwrap();
    let runner = RecordingXctraceRunner {
        xml: Some(xml),
        ..Default::default()
    };
    let cli = hotlap::cli::Cli::parse_from([
        "hotlap",
        kind,
        "--json",
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "workload",
    ]);
    let output = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos")
        .map_err(|e| e.to_string())?;
    let manifest: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(manifest["measurement"]["template"], "System Trace");
    assert_eq!(manifest["measurement"]["weight_unit"], "nanoseconds");
    let commands = runner.commands.lock().unwrap();
    assert_eq!(commands.len(), 3);
    assert!(
        commands[0]
            .args
            .windows(2)
            .any(|w| w == ["--template", "System Trace"])
    );
    assert_eq!(
        commands[1].args.last().unwrap(),
        &format!(r#"//table[@schema="{schema}"]"#)
    );
    assert!(!root.path().join("flamegraph.svg").exists());
    Ok(serde_json::from_slice(&std::fs::read(root.path().join("summary.json")).unwrap()).unwrap())
}

#[test]
fn reports_referenced_target_syscalls_in_seconds() {
    let summary=system_trace("syscalls","syscall",r#"<table>
    <row><thread><process id="p"><pid>42</pid></process></thread><syscall id="s" fmt="read">BSC_read</syscall><duration id="d">125000000</duration><process ref="p"/></row>
    <row><syscall ref="s"/><duration ref="d"/><process ref="p"/></row>
    <row><syscall ref="s"/><duration>500000000</duration><process pid="88"/></row></table>"#).unwrap();
    assert_eq!(summary["by_syscall"]["read"]["calls"], 2);
    assert_eq!(summary["total_seconds"], 0.25);
    assert_eq!(summary["syscalls"][0]["mean_seconds"], 0.125);
}

#[test]
fn reports_target_thread_waits_without_launch_suspension_or_preemption() {
    let ts_xml = r#"<table>
        <row><start-time>0</start-time><thread id="t"><tid>11</tid><process id="p"><pid>42</pid></process></thread><thread-state id="b">Blocked</thread-state><duration>9000000</duration><process ref="p"/></row>
        <row><start-time>9000000</start-time><thread ref="t"/><thread-state>Preempted</thread-state><duration>25</duration><process ref="p"/></row>
        <row><start-time>9000025</start-time><thread ref="t"/><thread-state ref="b"/><duration>100</duration><process ref="p"/><thread><tid>66</tid></thread></row>
        <row><start-time>100</start-time><thread-state ref="b"/><duration>200</duration><process pid="88"/></row></table>"#;
    let cs_xml = r#"<table>
        <row><event-time>9000025</event-time><thread id="t"><tid>11</tid><process id="p"><pid>42</pid></process></thread><process ref="p"/><thread-state>Blocked</thread-state><tagged-backtrace><frame name="__ulock_wait"/><frame name="main"/></tagged-backtrace></row>
        </table>"#;
    for kind in ["async", "offcpu"] {
        let root = tempfile::tempdir().unwrap();
        let runner = RecordingXctraceRunner {
            xml: Some(ts_xml),
            switch_xml: Some(cs_xml),
            ..Default::default()
        };
        let cli = hotlap::cli::Cli::parse_from([
            "hotlap",
            kind,
            "--json",
            "--out",
            root.path().to_str().unwrap(),
            "--",
            "workload",
        ]);
        let output = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos").unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(manifest["measurement"]["template"], "System Trace");
        assert_eq!(manifest["measurement"]["weight_unit"], "nanoseconds");
        let commands = runner.commands.lock().unwrap();
        assert_eq!(commands.len(), 4);
        assert_eq!(
            commands[1].args.last().unwrap(),
            r#"//table[@schema="thread-state"]"#
        );
        assert_eq!(
            commands[2].args.last().unwrap(),
            r#"//table[@schema="context-switch-sample"]"#
        );
        let summary_bytes = std::fs::read(root.path().join("summary.json")).unwrap();
        assert!(
            summary_bytes.ends_with(b"\n"),
            "{kind} summary.json missing trailing newline"
        );
        let summary: serde_json::Value = serde_json::from_slice(&summary_bytes).unwrap();
        assert_eq!(summary["total_blocked_ns"], 100);
        assert_eq!(summary["boundaries"]["raw_blocked"]["ns"], 9_000_100);
        assert_eq!(
            summary["boundaries"]["excluded_zero_origin_blocked"]["ns"],
            9_000_000
        );
        assert_eq!(summary["blocked_stacks"]["attributed_ns"], 100);
        assert_eq!(summary["blocked_stacks"]["unattributed_ns"], 0);
        assert_eq!(summary["blocked_stacks"]["frame_scope"], "user");
        assert_eq!(summary["threads"][0]["tid"], 11);
        assert_eq!(summary["threads"][0]["preempted_ns"], 25);

        let folded = std::fs::read_to_string(root.path().join("stacks.folded")).unwrap();
        assert_eq!(folded, "main;__ulock_wait 100\n");
        let svg = std::fs::read_to_string(root.path().join("flamegraph.svg")).unwrap();
        assert!(svg.contains("nanoseconds"));
        let parsed = hotlap::flamegraph::analysis::parse_flamegraph(&svg).unwrap();
        assert_eq!(parsed.total_samples, 100);
        assert!(
            manifest["artifacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str().unwrap().ends_with("flamegraph.svg"))
        );
    }
}

#[test]
fn rejects_missing_target_and_invalid_system_trace_intervals() {
    assert!(
        system_trace(
            "latency",
            "syscall",
            r#"<table><row><process pid="42"/><duration ref="bad"/></row></table>"#
        )
        .unwrap_err()
        .contains("reference")
    );
    let root = tempfile::tempdir().unwrap();
    let runner = RecordingXctraceRunner {
        xml: Some(r#"<table><row><process pid="88"/></row></table>"#),
        switch_xml: Some("<table></table>"),
        ..Default::default()
    };
    let cli = hotlap::cli::Cli::parse_from([
        "hotlap",
        "offcpu",
        "--json",
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "workload",
    ]);
    assert!(
        hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos")
            .unwrap_err()
            .to_string()
            .contains("no xctrace")
    );
}
