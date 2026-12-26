use std::sync::Mutex;

use hotlap::backends::heaptrack::HeaptrackBackend;
use hotlap::backends::{ProfileRequest, ProfilerBackend};
use hotlap::cli::{PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use hotlap::tools::{ResolvedTool, ToolSource, ToolSpec};

#[test]
fn heaptrack_backend_writes_heap_summary_artifacts() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("heap");
    let runner = RecordingHeaptrackRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Memory,
        command: vec!["target/release/app".to_string(), "--serve".to_string()],
        out_dir: out,
        name: None,
        json: false,
        symbols: false,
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

    let result = HeaptrackBackend::new(&runner)
        .profile(&request)
        .expect("heaptrack profile");

    assert!(runner.first_heaptrack_capture_output());

    assert!(result.layout.raw_profile("heaptrack").is_file());
    assert_eq!(
        std::fs::read_to_string(result.layout.command_txt()).expect("command txt"),
        "target/release/app --serve\n"
    );
    let persisted_logs = format!(
        "{}{}{}",
        std::fs::read_to_string(result.layout.stdout_log()).unwrap(),
        std::fs::read_to_string(result.layout.stderr_log()).unwrap(),
        std::fs::read_to_string(result.layout.tool_errors_log()).unwrap(),
    );
    assert!(persisted_logs.contains("[REDACTED]"));
    assert!(!persisted_logs.contains("heaptrack-stdout-cookie"));
    assert!(!persisted_logs.contains("heaptrack-stderr-cookie"));
    assert!(
        !std::fs::read_to_string(result.layout.summary_txt())
            .unwrap()
            .contains("heaptrack-print-cookie")
    );
    assert_eq!(
        std::fs::read_to_string(result.layout.summary_txt()).expect("summary txt"),
        "total allocations: 42\npeak heap memory consumption: 1024 bytes\n"
    );
    let summary_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(result.layout.summary_json()).unwrap())
            .expect("summary json");
    assert_eq!(summary_json["total_allocations"], 42);
    assert_eq!(summary_json["peak_heap_bytes"], 1024);
    assert_eq!(summary_json["temporary_allocations"], 5);
    assert_eq!(summary_json["leaked_bytes"], 256);
    assert_eq!(summary_json["peak_rss_bytes"], 4096);
    assert_eq!(summary_json["runtime_seconds"], 1.5);
    assert_eq!(runner.programs(), vec!["heaptrack", "heaptrack_print"]);
    assert_eq!(
        runner
            .commands
            .lock()
            .unwrap()
            .iter()
            .find(|command| command.program == "heaptrack" && command.args != ["--version"])
            .map(|command| command.args.clone()),
        Some(vec![
            "--record-only".to_string(),
            "-o".to_string(),
            result.layout.raw_profile("heaptrack").display().to_string(),
            "target/release/app".to_string(),
            "--serve".to_string(),
        ])
    );
    assert_eq!(
        result.manifest.actual_backend,
        hotlap::manifest::BackendName::Heaptrack
    );
}

#[test]
fn heaptrack_backend_uses_suffixed_raw_output_when_heaptrack_creates_one() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("heap");
    let runner = SuffixedHeaptrackRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Memory,
        command: vec!["target/release/app".to_string()],
        out_dir: out,
        name: None,
        json: false,
        symbols: false,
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

    let result = HeaptrackBackend::new(&runner)
        .profile(&request)
        .expect("heaptrack profile");

    let raw_output = result.layout.raw_profile("heaptrack.1234.zst");
    assert!(raw_output.is_file());
    assert_eq!(runner.heaptrack_print_inputs(), vec![raw_output]);
    assert!(
        result
            .manifest
            .artifacts
            .contains(&result.layout.raw_profile("heaptrack.1234.zst"))
    );
}

#[test]
fn heaptrack_backend_preflights_heaptrack_print_before_launch() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("heap");
    std::fs::create_dir_all(&out).expect("out dir");
    std::fs::write(out.join("run.json"), "previous run").expect("previous run.json");
    let runner = MissingHeaptrackPrintRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Memory,
        command: vec!["target/release/app".to_string(), "--serve".to_string()],
        out_dir: out.clone(),
        name: None,
        json: false,
        symbols: false,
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

    let error = HeaptrackBackend::new(&runner)
        .profile(&request)
        .expect_err("missing heaptrack_print");

    assert!(error.to_string().contains("heaptrack_print"));
    assert_eq!(runner.programs(), [] as [std::string::String; 0]);
    assert!(!root.path().join("heap/profile.raw.heaptrack").exists());
    assert_eq!(
        std::fs::read_to_string(out.join("run.json")).expect("preserved run.json"),
        "previous run"
    );
}

#[test]
fn heaptrack_backend_preserves_artifacts_and_exit_status_on_nonzero_with_raw_output() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("heap");
    let runner = NonzeroHeaptrackRunner {
        status_code: Some(5),
        write_raw: true,
        stderr: b"heaptrack warning\n".to_vec(),
    };
    let request = ProfileRequest {
        kind: ProfileKind::Memory,
        command: vec!["false".to_string()],
        out_dir: out,
        name: None,
        json: false,
        symbols: false,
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

    let result = HeaptrackBackend::new(&runner)
        .profile(&request)
        .expect("preserve artifacts");
    assert_eq!(result.manifest.exit_status, Some(5));
    assert_eq!(result.completion.exit_code().unwrap(), 5);
    assert!(result.layout.summary_json().is_file());
    assert!(result.layout.run_json().is_file());
    assert_eq!(
        std::fs::read_to_string(result.layout.tool_errors_log()).expect("tool errors"),
        "heaptrack exited with Some(5): heaptrack warning\n"
    );
}

#[test]
fn heaptrack_backend_fails_on_nonzero_without_raw_output() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("heap");
    let runner = NonzeroHeaptrackRunner {
        status_code: Some(2),
        write_raw: false,
        stderr: b"launch failed".to_vec(),
    };
    let request = ProfileRequest {
        kind: ProfileKind::Memory,
        command: vec!["missing".to_string()],
        out_dir: out.clone(),
        name: None,
        json: false,
        symbols: false,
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

    let error = HeaptrackBackend::new(&runner)
        .profile(&request)
        .expect_err("missing raw output");
    assert!(error.to_string().contains("heaptrack exited with Some(2)"));
    assert_eq!(
        std::fs::read_to_string(out.join("tool-errors.log")).expect("tool errors"),
        "heaptrack exited with Some(2): launch failed\n"
    );
}

#[test]
fn heaptrack_backend_rejects_unsupported_controls_and_preserves_existing_artifacts() {
    type ControlCase = (&'static str, fn(&mut ProfileRequest));
    let runner = RecordingHeaptrackRunner::default();
    let cases: [ControlCase; 7] = [
        ("--frequency", |r| r.frequency = 99),
        ("--event", |r| r.event = PerfEvent::Cycles),
        ("--call-graph", |r| r.call_graph = PerfCallGraph::Fp),
        ("--symbols", |r| r.symbols = true),
        ("--symbolizer", |r| {
            r.symbolizer = SymbolizerKind::Addr2line;
        }),
        ("--duration-secs", |r| r.duration_secs = 15),
        ("--offcpu-method", |r| {
            r.offcpu_method = Some(hotlap::backends::offcpu::OffcpuMethod::Bpftrace);
        }),
    ];
    for (flag, mutate) in cases {
        let root = tempfile::tempdir().expect("tempdir");
        let out = root.path().join("heap");
        std::fs::create_dir_all(&out).expect("out dir");
        std::fs::write(out.join("run.json"), "previous run").expect("previous run.json");
        let mut request = ProfileRequest {
            kind: ProfileKind::Memory,
            command: vec!["true".to_string()],
            out_dir: out.clone(),
            name: None,
            json: false,
            symbols: false,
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
        mutate(&mut request);
        let error = HeaptrackBackend::new(&runner)
            .profile(&request)
            .expect_err("unsupported control");
        assert!(error.to_string().contains(flag), "{flag}: {error}");
        assert_eq!(
            std::fs::read_to_string(out.join("run.json")).expect("preserved"),
            "previous run"
        );
    }
    assert_eq!(runner.programs(), [] as [std::string::String; 0]);
}

struct NonzeroHeaptrackRunner {
    status_code: Option<i32>,
    write_raw: bool,
    stderr: Vec<u8>,
}

impl CommandRunner for NonzeroHeaptrackRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        match command.program.as_str() {
            "heaptrack" if command.args == ["--version"] => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"heaptrack fake version\n".to_vec(),
                stderr: Vec::new(),
            }),
            "heaptrack" => {
                if self.write_raw {
                    let output_prefix = command
                        .args
                        .windows(2)
                        .find(|window| window[0] == "-o")
                        .map(|window| window[1].as_str())
                        .expect("heaptrack output prefix");
                    std::fs::write(output_prefix, b"raw heaptrack bytes")?;
                }
                Ok(CommandOutput {
                    status_code: self.status_code,
                    stdout: Vec::new(),
                    stderr: self.stderr.clone(),
                })
            }
            "heaptrack_print" => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"total allocations: 7\npeak heap memory consumption: 64 bytes\n".to_vec(),
                stderr: Vec::new(),
            }),
            program => panic!("unexpected command: {program}"),
        }
    }
}

#[derive(Default)]
struct RecordingHeaptrackRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl RecordingHeaptrackRunner {
    fn programs(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .map(|command| command.program.clone())
            .collect()
    }

    fn first_heaptrack_capture_output(&self) -> bool {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .find(|command| command.program == "heaptrack")
            .is_some_and(|command| command.capture_output)
    }
}

impl CommandRunner for RecordingHeaptrackRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        match command.program.as_str() {
            "heaptrack" if command.args == ["--version"] => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"heaptrack fake version\n".to_vec(),
                stderr: Vec::new(),
            }),
            "heaptrack" => {
                let output_prefix = command
                    .args
                    .windows(2)
                    .find(|window| window[0] == "-o")
                    .map(|window| window[1].as_str())
                    .expect("heaptrack output prefix");
                std::fs::write(output_prefix, b"raw heaptrack bytes")?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: b"RELEASE_COOKIE=heaptrack-stdout-cookie\n".to_vec(),
                    stderr: b"-setcookie heaptrack-stderr-cookie\n".to_vec(),
                })
            }
            "heaptrack_print" => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"reading file for 'erl' '-setcookie' 'heaptrack-print-cookie'\ntotal allocations: 42\npeak heap memory consumption: 1024 bytes\ntemporary memory allocations: 5\ntotal memory leaked: 256B\npeak RSS (including heaptrack overhead): 4.096K\ntotal runtime: 1.5s\n"
                    .to_vec(),
                stderr: Vec::new(),
            }),
            program => panic!("unexpected command: {program}"),
        }
    }
}

#[test]
fn heaptrack_backend_preserves_trailing_flags_after_token_redacted_cookie() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("heap");
    let runner = RecordingHeaptrackRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Memory,
        command: vec![
            "erl".to_string(),
            "-setcookie".to_string(),
            "cmd-canary".to_string(),
            "-noshell".to_string(),
        ],
        out_dir: out,
        name: None,
        json: false,
        symbols: false,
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

    let result = HeaptrackBackend::new(&runner)
        .profile(&request)
        .expect("heaptrack profile");
    let cmd_txt = std::fs::read_to_string(result.layout.command_txt()).expect("command txt");
    assert_eq!(cmd_txt, "erl -setcookie [REDACTED] -noshell\n");
    assert!(!cmd_txt.contains("cmd-canary"));
}

#[derive(Default)]
struct SuffixedHeaptrackRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl SuffixedHeaptrackRunner {
    fn heaptrack_print_inputs(&self) -> Vec<std::path::PathBuf> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .filter(|command| command.program == "heaptrack_print")
            .filter_map(|command| command.args.first())
            .map(std::path::PathBuf::from)
            .collect()
    }
}

impl CommandRunner for SuffixedHeaptrackRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        match command.program.as_str() {
            "heaptrack" if command.args == ["--version"] => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"heaptrack fake version\n".to_vec(),
                stderr: Vec::new(),
            }),
            "heaptrack" => {
                let output_prefix = command
                    .args
                    .windows(2)
                    .find(|window| window[0] == "-o")
                    .map(|window| window[1].as_str())
                    .expect("heaptrack output prefix");
                std::fs::write(
                    format!("{output_prefix}.1234.zst"),
                    b"compressed heaptrack bytes",
                )?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            "heaptrack_print" => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"total allocations: 9\npeak heap memory consumption: 128 bytes\n".to_vec(),
                stderr: Vec::new(),
            }),
            program => panic!("unexpected command: {program}"),
        }
    }
}

#[derive(Default)]
struct MissingHeaptrackPrintRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl MissingHeaptrackPrintRunner {
    fn programs(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .map(|command| command.program.clone())
            .collect()
    }
}

impl CommandRunner for MissingHeaptrackPrintRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        panic!("preflight should fail before running commands: {command:?}");
    }

    fn resolve_tool(&self, tool: &ToolSpec) -> std::io::Result<ResolvedTool> {
        if tool.name == "heaptrack_print" {
            return Err(std::io::Error::other(
                "heaptrack_print is required but was not found on PATH; install it or add it to devenv.nix",
            ));
        }

        Ok(ResolvedTool {
            name: tool.name.to_string(),
            path: tool.name.to_string(),
            source: ToolSource::Path,
            version: Some(format!("{} fake version", tool.name)),
            launch_program: tool.name.to_string(),
            launch_args: Vec::new(),
        })
    }
}
