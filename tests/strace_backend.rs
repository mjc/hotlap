use std::sync::Mutex;

use hotlap::backends::strace::StraceBackend;
use hotlap::backends::{ProfileRequest, ProfilerBackend};
use hotlap::cli::{PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

#[test]
fn strace_backend_writes_syscall_summary_artifacts() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("latency");
    let runner = RecordingStraceRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Latency,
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

    let result = StraceBackend::new(&runner)
        .profile(&request)
        .expect("strace profile");

    assert!(runner.first_strace_capture_output());

    assert!(result.layout.raw_profile("strace").is_file());
    assert_eq!(
        std::fs::read_to_string(result.layout.command_txt()).expect("command txt"),
        "target/release/app --serve\n"
    );
    assert_eq!(
        std::fs::read_to_string(result.layout.summary_txt()).expect("summary txt"),
        "syscall calls: 2\nsyscall seconds: 0.003500\nwrite: calls=1 seconds=0.002500\nread: calls=1 seconds=0.001000\n"
    );
    let summary_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(result.layout.summary_json()).unwrap())
            .expect("summary json");
    assert_eq!(summary_json["total_calls"], 2);
    assert_eq!(summary_json["by_syscall"]["read"]["calls"], 1);
    assert_eq!(summary_json["syscalls"][0]["name"], "write");
    assert_eq!(summary_json["syscalls"][0]["mean_seconds"], 0.0025);
    assert!(
        summary_json["syscalls"][0]["percent_of_syscall_time"]
            .as_f64()
            .unwrap()
            > 70.0
    );
    assert_eq!(runner.programs(), vec!["strace"]);
    assert_eq!(
        result.manifest.actual_backend,
        hotlap::manifest::BackendName::Strace
    );
}

#[test]
fn strace_backend_rejects_cookie_bearing_launch_before_tracing() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("latency");
    let runner = RecordingStraceRunner::default();
    let request = ProfileRequest {
        kind: ProfileKind::Latency,
        command: vec![
            "erl".to_string(),
            "-setcookie".to_string(),
            "strace-execve-canary".to_string(),
            "-noshell".to_string(),
        ],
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

    let err = StraceBackend::new(&runner)
        .profile(&request)
        .expect_err("cookie-bearing strace launch must fail before tracing");
    assert!(!err.to_string().contains("strace-execve-canary"));
    assert_eq!(runner.programs(), [] as [String; 0]);
    assert!(!out.join("profile.raw.strace").exists());

    // Non-BEAM filename containing a substring like MY_RELEASE_COOKIE= must not be refused.
    let safe_request = ProfileRequest {
        command: vec![
            "cat".to_string(),
            "./MY_RELEASE_COOKIE=notes.txt".to_string(),
        ],
        ..request
    };
    assert!(StraceBackend::new(&runner).profile(&safe_request).is_ok());
}

#[test]
fn strace_backend_preserves_artifacts_and_exit_status_on_nonzero_with_trace() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("latency");
    let runner = NonzeroStraceRunner {
        status_code: Some(9),
        write_trace: true,
        stderr: b"strace warning\n".to_vec(),
    };
    let request = ProfileRequest {
        kind: ProfileKind::Latency,
        command: vec!["false".to_string()],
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

    let result = StraceBackend::new(&runner)
        .profile(&request)
        .expect("preserve artifacts");
    assert_eq!(result.manifest.exit_status, Some(9));
    assert_eq!(result.completion.exit_code().unwrap(), 9);
    assert!(result.layout.summary_json().is_file());
    assert!(result.layout.run_json().is_file());
    assert_eq!(
        std::fs::read_to_string(result.layout.tool_errors_log()).expect("tool errors"),
        "strace exited with Some(9): strace warning\n"
    );
}

#[test]
fn strace_backend_fails_on_nonzero_without_trace() {
    let root = tempfile::tempdir().expect("tempdir");
    let out = root.path().join("latency");
    let runner = NonzeroStraceRunner {
        status_code: Some(1),
        write_trace: false,
        stderr: b"ptrace denied".to_vec(),
    };
    let request = ProfileRequest {
        kind: ProfileKind::Latency,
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

    let error = StraceBackend::new(&runner)
        .profile(&request)
        .expect_err("missing trace");
    assert!(error.to_string().contains("strace exited with Some(1)"));
    assert_eq!(
        std::fs::read_to_string(out.join("tool-errors.log")).expect("tool errors"),
        "strace exited with Some(1): ptrace denied\n"
    );
}

#[test]
fn strace_backend_rejects_unsupported_controls_and_preserves_existing_artifacts() {
    type ControlCase = (&'static str, fn(&mut ProfileRequest));
    let runner = RecordingStraceRunner::default();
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
        let out = root.path().join("latency");
        std::fs::create_dir_all(&out).expect("out dir");
        std::fs::write(out.join("run.json"), "previous run").expect("previous run.json");
        let mut request = ProfileRequest {
            kind: ProfileKind::Latency,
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
        let error = StraceBackend::new(&runner)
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

struct NonzeroStraceRunner {
    status_code: Option<i32>,
    write_trace: bool,
    stderr: Vec<u8>,
}

impl CommandRunner for NonzeroStraceRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        if command.args == ["--version"] {
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"strace fake version\n".to_vec(),
                stderr: Vec::new(),
            });
        }
        if command.program == "strace" && self.write_trace {
            let output_path = command
                .args
                .windows(2)
                .find(|window| window[0] == "-o")
                .map(|window| window[1].as_str())
                .expect("strace output");
            std::fs::write(
                output_path,
                "123 12:00:00.000000 read(3, \"abc\", 3) = 3 <0.001000>\n",
            )?;
        }
        Ok(CommandOutput {
            status_code: self.status_code,
            stdout: Vec::new(),
            stderr: self.stderr.clone(),
        })
    }
}

#[derive(Default)]
struct RecordingStraceRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl RecordingStraceRunner {
    fn programs(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .map(|command| command.program.clone())
            .collect()
    }

    fn first_strace_capture_output(&self) -> bool {
        self.commands
            .lock()
            .unwrap()
            .iter()
            .find(|command| command.program == "strace")
            .is_some_and(|command| command.capture_output)
    }
}

impl CommandRunner for RecordingStraceRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        if command.args == ["--version"] {
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"strace fake version\n".to_vec(),
                stderr: Vec::new(),
            });
        }
        if command.program == "strace" {
            let output_path = command
                .args
                .windows(2)
                .find(|window| window[0] == "-o")
                .map(|window| window[1].as_str())
                .expect("strace output");
            std::fs::write(
                output_path,
                "123 12:00:00.000000 read(3, \"abc\", 3) = 3 <0.001000>\n123 12:00:00.002000 write(1, \"x\", 1) = 1 <0.002500>\n",
            )?;
        }
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}
