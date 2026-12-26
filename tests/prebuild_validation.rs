use clap::Parser;
use hotlap::backends::capabilities::{
    DurationSupport, backend_capabilities, linux_offcpu_capabilities, macos_xctrace_capabilities,
};
use hotlap::backends::offcpu::OffcpuMethod;
use hotlap::cargo_cli::{CargoCli, normalize_cargo_args};
use hotlap::cli::{Cli, ProfileKind};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use hotlap::tools::{ResolvedTool, ToolSpec};
use std::path::Path;

struct ForbidBuildAndLaunch;

impl CommandRunner for ForbidBuildAndLaunch {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        panic!(
            "static validation must reject before invoking `{}` {:?}",
            command.program, command.args
        );
    }

    fn resolve_tool(&self, tool: &ToolSpec) -> std::io::Result<ResolvedTool> {
        panic!(
            "static validation must reject before resolving tool `{}`",
            tool.name
        );
    }
}

fn seed_previous_run(dir: &Path) -> Vec<(std::path::PathBuf, &'static str)> {
    std::fs::create_dir_all(dir).expect("create run dir");
    let files = vec![
        (dir.join("run.json"), "{\"name\":\"previous-good\"}\n"),
        (dir.join("summary.json"), "{\"total\":42}\n"),
        (dir.join("stacks.folded"), "work 42\n"),
        (dir.join("profile.raw.perf.data"), "raw-bytes"),
    ];
    for (path, content) in &files {
        std::fs::write(path, content).expect("seed previous artifact");
    }
    files
}

fn assert_previous_run_intact(files: &[(std::path::PathBuf, &str)]) {
    for (path, expected) in files {
        assert_eq!(
            std::fs::read_to_string(path).expect("read seeded artifact"),
            *expected,
            "previous run artifact changed: {}",
            path.display()
        );
    }
}

fn write_two_bin_project(root: &Path) {
    std::fs::create_dir_all(root.join("src/bin")).expect("create src/bin");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"ux-two-bin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(root.join("src/bin/alpha.rs"), "fn main() {}\n").expect("write alpha.rs");
    std::fs::write(root.join("src/bin/beta.rs"), "fn main() {}\n").expect("write beta.rs");
}

const PREBUILD_REJECTION_CASES: &[(&str, &[&str], &[&str])] = &[
    (
        "macos",
        &[
            "--profile",
            "profiling",
            "cpu",
            "--bin",
            "alpha",
            "--frequency",
            "199",
            "--json",
        ],
        &["--frequency", "macos", "macos_xctrace", "template controls"],
    ),
    (
        "macos",
        &["cpu", "--bin", "alpha", "--event", "cycles"],
        &["--event", "macos", "macos_xctrace"],
    ),
    (
        "macos",
        &["cpu", "--bin", "alpha", "--call-graph", "fp"],
        &["--call-graph", "macos", "macos_xctrace"],
    ),
    (
        "macos",
        &["cpu", "--bin", "alpha", "--no-symbols"],
        &["--no-symbols", "macos", "macos_xctrace"],
    ),
    (
        "macos",
        &["cpu", "--bin", "alpha", "--symbolizer", "addr2line"],
        &["--symbolizer", "macos", "macos_xctrace"],
    ),
    (
        "macos",
        &["cpu", "--bin", "alpha", "--duration-secs", "5"],
        &["--duration-secs", "macos", "macos_xctrace"],
    ),
    (
        "macos",
        &["cpu", "--bin", "alpha", "--offcpu-method", "bpftrace"],
        &["--offcpu-method"],
    ),
    (
        "macos",
        &["memory", "--bin", "alpha", "--frequency", "199"],
        &["--frequency", "macos", "macos_malloc_history"],
    ),
    (
        "macos",
        &["latency", "--bin", "alpha", "--duration-secs", "5"],
        &["--duration-secs", "macos", "macos_xctrace"],
    ),
    (
        "macos",
        &["offcpu", "--bin", "alpha", "--offcpu-method", "perf-sched"],
        &["--offcpu-method", "macOS"],
    ),
    (
        "macos",
        &["async", "--bin", "alpha", "--frequency", "199"],
        &["--frequency", "macos"],
    ),
    (
        "linux",
        &["memory", "--bin", "alpha", "--frequency", "199"],
        &["--frequency", "linux", "heaptrack"],
    ),
    (
        "linux",
        &["latency", "--bin", "alpha", "--event", "cycles"],
        &["--event", "linux", "strace"],
    ),
    (
        "linux",
        &[
            "offcpu",
            "--bin",
            "alpha",
            "--offcpu-method",
            "perf-sched",
            "--duration-secs",
            "5",
        ],
        &["--duration-secs", "linux", "perf-sched", "bpftrace"],
    ),
    (
        "linux",
        &["cpu", "--bin", "alpha", "--offcpu-method", "bpftrace"],
        &["--offcpu-method"],
    ),
    (
        "linux",
        &["cpu", "--bin", "alpha", "--async-backend", "os-threads"],
        &["--async-backend"],
    ),
    (
        "linux",
        &[
            "async",
            "--bin",
            "alpha",
            "--tokio-console-addr",
            "file://localhost/tmp/hotlap.sock",
        ],
        &["Unix socket"],
    ),
    (
        "linux",
        &[
            "async",
            "--bin",
            "alpha",
            "--with-os-threads",
            "--async-backend",
            "os-threads",
        ],
        &["--with-os-threads"],
    ),
    (
        "freebsd",
        &["cpu", "--bin", "alpha"],
        &["freebsd", "not supported"],
    ),
];

fn push_args_with_out(argv: &mut Vec<String>, extra_args: &[&str], out: &std::path::Path) {
    let split = extra_args
        .iter()
        .position(|arg| *arg == "--")
        .unwrap_or(extra_args.len());
    argv.extend(extra_args[..split].iter().map(|s| (*s).to_string()));
    argv.extend(["--out".to_string(), out.display().to_string()]);
    argv.extend(extra_args[split..].iter().map(|s| (*s).to_string()));
}

#[test]
fn cargo_hotlap_rejects_unsupported_options_before_building_or_modifying_out() {
    for (platform, extra_args, expected_substrings) in PREBUILD_REJECTION_CASES {
        let root = tempfile::tempdir().expect("tempdir");
        let previous = seed_previous_run(&root.path().join("latest"));
        let mut argv = vec!["cargo".to_string(), "hotlap".to_string()];
        push_args_with_out(&mut argv, extra_args, &root.path().join("latest"));

        let cli = CargoCli::parse_from(normalize_cargo_args(argv));
        let error = hotlap::run_parsed_cargo_cli_with_runner_on_platform(
            cli,
            &ForbidBuildAndLaunch,
            platform,
        )
        .expect_err("expected pre-build validation failure")
        .to_string();

        for expected in *expected_substrings {
            assert!(
                error.contains(expected),
                "platform={platform} args={extra_args:?}: expected `{expected}` in `{error}`"
            );
        }
        assert_previous_run_intact(&previous);
    }
}

#[test]
fn hotlap_direct_cli_rejects_unsupported_controls_and_preserves_previous_run() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            "macos",
            &["cpu", "--frequency", "199", "--", "must-not-run"],
            &["--frequency", "macos", "macos_xctrace"],
        ),
        (
            "linux",
            &["memory", "--frequency", "199", "--", "must-not-run"],
            &["--frequency", "linux", "heaptrack"],
        ),
        (
            "linux",
            &[
                "offcpu",
                "--offcpu-method",
                "perf-sched",
                "--duration-secs",
                "5",
                "--",
                "must-not-run",
            ],
            &["--duration-secs", "linux", "perf-sched"],
        ),
        (
            "linux",
            &[
                "async",
                "--async-backend",
                "os-threads",
                "--offcpu-method",
                "perf-sched",
                "--duration-secs",
                "5",
                "--",
                "must-not-run",
            ],
            &["--duration-secs", "linux", "perf-sched"],
        ),
        (
            "linux",
            &[
                "async",
                "--offcpu-method",
                "perf-sched",
                "--duration-secs",
                "5",
                "--",
                "must-not-run",
            ],
            &["--duration-secs", "linux", "perf-sched"],
        ),
    ];

    for (platform, extra_args, expected_substrings) in cases {
        let root = tempfile::tempdir().expect("tempdir");
        let previous = seed_previous_run(&root.path().join("latest"));
        let mut argv = vec!["hotlap".to_string()];
        push_args_with_out(&mut argv, extra_args, &root.path().join("latest"));

        let cli = Cli::parse_from(argv);
        let error =
            hotlap::run_parsed_cli_with_runner_on_platform(cli, &ForbidBuildAndLaunch, platform)
                .expect_err("expected validation failure")
                .to_string();

        for expected in *expected_substrings {
            assert!(
                error.contains(expected),
                "platform={platform} args={extra_args:?}: expected `{expected}` in `{error}`"
            );
        }
        assert_previous_run_intact(&previous);
    }
}

#[cfg(unix)]
#[test]
fn cargo_hotlap_binary_rejects_invalid_flag_before_invoking_cargo_and_emits_json() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("tempdir");
    let project = root.path().join("project");
    write_two_bin_project(&project);
    let previous = seed_previous_run(&root.path().join("latest"));

    let bin_dir = root.path().join("fake-bin");
    std::fs::create_dir_all(&bin_dir).expect("create fake-bin");
    let sentinel = root.path().join("cargo-was-invoked");
    let fake_cargo = bin_dir.join("cargo");
    std::fs::write(
        &fake_cargo,
        format!(
            "#!/bin/sh\necho \"$@\" > '{}'\nexit 99\n",
            sentinel.display()
        ),
    )
    .expect("write fake cargo");
    std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake cargo");

    let args: &[&str] = if cfg!(target_os = "macos") {
        &["cpu", "--bin", "alpha", "--frequency", "199", "--json"]
    } else {
        &["memory", "--bin", "alpha", "--frequency", "199", "--json"]
    };

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cargo-hotlap"))
        .current_dir(&project)
        .env("PATH", &bin_dir)
        .args(args)
        .args(["--out", root.path().join("latest").to_str().unwrap()])
        .output()
        .expect("run cargo-hotlap");

    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !sentinel.exists(),
        "cargo must not be invoked for statically invalid flags; captured: {:?}",
        std::fs::read_to_string(&sentinel)
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("JSON failure envelope");
    assert_eq!(envelope["status"], "failed");
    assert!(envelope["error"].as_str().unwrap().contains("--frequency"));
    assert_previous_run_intact(&previous);
}

#[test]
fn cargo_hotlap_manifest_path_forms_select_same_targets_and_report_absent_manifest() {
    let root = tempfile::tempdir().expect("tempdir");
    let nested = root.path().join("sub dir");
    write_two_bin_project(&nested);
    let previous = seed_previous_run(&root.path().join("latest"));
    let out = root.path().join("latest");
    let absolute_manifest = nested.join("Cargo.toml");

    let cases: &[(&Path, &str)] = &[
        (&nested, "Cargo.toml"),
        (&nested, "./Cargo.toml"),
        (root.path(), "sub dir/Cargo.toml"),
        (root.path(), absolute_manifest.to_str().unwrap()),
    ];

    for (cwd, manifest) in cases {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_cargo-hotlap"))
            .current_dir(cwd)
            .args([
                "cpu",
                "--manifest-path",
                manifest,
                "--out",
                out.to_str().unwrap(),
                "--json",
            ])
            .output()
            .expect("run cargo-hotlap");

        assert_eq!(output.status.code(), Some(1), "manifest={manifest}");
        let envelope: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("JSON error envelope");
        let message = envelope["error"].as_str().expect("error string");
        assert!(
            message.contains("alpha") && message.contains("beta"),
            "manifest={manifest}: expected both targets in `{message}`"
        );
        assert_previous_run_intact(&previous);
    }

    let missing = std::process::Command::new(env!("CARGO_BIN_EXE_cargo-hotlap"))
        .current_dir(&nested)
        .args([
            "cpu",
            "--manifest-path",
            "missing.toml",
            "--out",
            out.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run cargo-hotlap with missing manifest");
    assert_eq!(missing.status.code(), Some(1));
    let envelope: serde_json::Value =
        serde_json::from_slice(&missing.stdout).expect("JSON error envelope");
    assert!(
        envelope["error"].as_str().unwrap().contains("missing.toml"),
        "expected missing.toml in `{}`",
        envelope["error"]
    );
    assert_previous_run_intact(&previous);
}

#[test]
fn backend_capabilities_table_matches_supported_platforms_and_controls() {
    let linux_cpu = backend_capabilities("linux", ProfileKind::Cpu).expect("linux cpu");
    assert_eq!(linux_cpu.backend, "linux_perf");
    assert!(linux_cpu.supports_pid && linux_cpu.supports_threads && linux_cpu.supports_frequency);
    assert_eq!(linux_cpu.duration, DurationSupport::AttachOnly);

    let linux_memory = backend_capabilities("linux", ProfileKind::Memory).expect("linux memory");
    assert_eq!(linux_memory.backend, "heaptrack");
    assert!(linux_memory.supports_pid);
    assert!(!linux_memory.supports_threads);
    assert_eq!(linux_memory.duration, DurationSupport::AttachOnly);
    assert!(!linux_memory.supports_frequency);
    assert!(!linux_memory.supports_event);
    assert!(!linux_memory.supports_call_graph);
    assert!(linux_memory.supports_no_symbols);
    assert!(!linux_memory.supports_symbols_override);

    let mac_cpu = macos_xctrace_capabilities(ProfileKind::Cpu, false);
    assert!(mac_cpu.supports_pid && !mac_cpu.supports_threads && !mac_cpu.supports_frequency);
    assert_eq!(mac_cpu.duration, DurationSupport::AttachOnly);

    let perf_sched = linux_offcpu_capabilities(OffcpuMethod::PerfSched);
    assert_eq!(perf_sched.duration, DurationSupport::Unsupported);
    let bpftrace = linux_offcpu_capabilities(OffcpuMethod::Bpftrace);
    assert_eq!(bpftrace.duration, DurationSupport::Always);

    assert!(backend_capabilities("freebsd", ProfileKind::Cpu).is_none());
    assert!(backend_capabilities("linux", ProfileKind::Async).is_none());
}

fn tokio_console_rejection_cases() -> Vec<(&'static str, Vec<&'static str>, Vec<&'static str>)> {
    vec![
        (
            "linux",
            vec![
                "async",
                "--bin",
                "alpha",
                "--with-os-threads",
                "--no-symbols",
            ],
            vec!["--no-symbols", "bpftrace"],
        ),
        (
            "linux",
            vec![
                "async",
                "--bin",
                "alpha",
                "--tokio-console-addr",
                "http://127.0.0.1:6669",
                "--offcpu-method",
                "bpftrace",
            ],
            vec!["--offcpu-method", "--tokio-console-addr"],
        ),
        (
            "linux",
            vec!["async", "--bin", "alpha", "--duration-secs", "0"],
            vec!["--duration-secs"],
        ),
        (
            "macos",
            vec!["async", "--bin", "alpha", "--duration-secs", "0"],
            vec!["--duration-secs"],
        ),
        (
            "macos",
            vec![
                "async",
                "--bin",
                "alpha",
                "--async-backend",
                "tokio-console",
                "--no-symbols",
            ],
            vec!["--no-symbols", "tokio_console"],
        ),
        (
            "linux",
            vec![
                "async",
                "--bin",
                "alpha",
                "--async-backend",
                "tokio-console",
                "--no-symbols",
            ],
            vec!["--no-symbols", "tokio_console"],
        ),
    ]
}

fn default_async_rejection_cases() -> Vec<(&'static str, Vec<&'static str>, Vec<&'static str>)> {
    let mut cases: Vec<(&str, Vec<&str>, Vec<&str>)> = vec![
        (
            "linux",
            vec!["async", "--bin", "alpha", "--no-symbols"],
            vec!["--no-symbols"],
        ),
        (
            "linux",
            vec![
                "async",
                "--bin",
                "alpha",
                "--offcpu-method",
                "bpftrace",
                "--no-symbols",
            ],
            vec!["--no-symbols", "bpftrace"],
        ),
        (
            "linux",
            vec![
                "async",
                "--bin",
                "alpha",
                "--offcpu-method",
                "perf-sched",
                "--duration-secs",
                "5",
            ],
            vec!["--duration-secs", "perf-sched"],
        ),
        (
            "linux",
            vec![
                "async",
                "--tokio-console-addr",
                "http://127.0.0.1:6669",
                "--duration-secs",
                "0",
            ],
            vec!["--duration-secs"],
        ),
        (
            "macos",
            vec![
                "async",
                "--async-endpoint",
                "http://127.0.0.1:6669",
                "--duration-secs",
                "0",
            ],
            vec!["--duration-secs"],
        ),
        (
            "linux",
            vec![
                "async",
                "--bin",
                "alpha",
                "--tokio-console-addr",
                "http://127.0.0.1:6669",
                "--duration-secs",
                "0",
            ],
            vec!["--duration-secs"],
        ),
    ];

    if cfg!(not(feature = "tokio-console")) {
        cases.push((
            "macos",
            vec!["async", "--bin", "alpha", "--duration-secs", "5"],
            vec!["--duration-secs", "macos_xctrace"],
        ));
    }
    if cfg!(feature = "tokio-console") {
        cases.extend(tokio_console_rejection_cases());
    }
    cases.push((
        "linux",
        vec!["cpu", "--bin", "alpha", "--duration-secs", "5"],
        vec!["--duration-secs", "linux_perf", "attach"],
    ));
    cases
}

#[test]
fn cargo_async_routes_reject_unsupported_controls_before_build() {
    for (platform, extra_args, expected_substrings) in default_async_rejection_cases() {
        let root = tempfile::tempdir().expect("tempdir");
        let previous = seed_previous_run(&root.path().join("latest"));
        let mut argv = vec!["cargo".to_string(), "hotlap".to_string()];
        push_args_with_out(&mut argv, &extra_args, &root.path().join("latest"));

        let cli = CargoCli::parse_from(normalize_cargo_args(argv));
        let error = hotlap::run_parsed_cargo_cli_with_runner_on_platform(
            cli,
            &ForbidBuildAndLaunch,
            platform,
        )
        .expect_err("expected pre-build async validation failure")
        .to_string();

        for expected in expected_substrings {
            assert!(
                error.contains(expected),
                "platform={platform} args={extra_args:?}: expected `{expected}` in `{error}`"
            );
        }
        assert_previous_run_intact(&previous);
    }
}

#[test]
fn direct_async_and_attach_cli_validate_constraints_and_duration() {
    let cli_cases: &[(&str, &[&str], &str)] = &[
        (
            "linux",
            &[
                "async",
                "--tokio-console-addr",
                "http://127.0.0.1:6669",
                "--duration-secs",
                "0",
            ],
            "--duration-secs",
        ),
        (
            "linux",
            &["async", "--no-symbols", "--", "must-not-run"],
            "--no-symbols",
        ),
        (
            "linux",
            &[
                "async",
                "--offcpu-method",
                "bpftrace",
                "--no-symbols",
                "--",
                "must-not-run",
            ],
            "--no-symbols",
        ),
        (
            "linux",
            &["cpu", "--tid", "0", "--duration-secs", "5"],
            "positive TIDs",
        ),
        (
            "linux",
            &["cpu", "--tid", "101", "--duration-secs", "0"],
            "--duration-secs",
        ),
        (
            "linux",
            &[
                "cpu",
                "--tid",
                "101",
                "--duration-secs",
                "5",
                "--",
                "must-not-run",
            ],
            "no command",
        ),
        (
            "linux",
            &["cpu", "--threads-of-pid", "0", "--duration-secs", "5"],
            "positive PID",
        ),
        (
            "linux",
            &["cpu", "--threads-of-pid", "99", "--duration-secs", "0"],
            "--duration-secs",
        ),
        (
            "linux",
            &[
                "cpu",
                "--threads-of-pid",
                "99",
                "--duration-secs",
                "5",
                "--",
                "must-not-run",
            ],
            "no command",
        ),
    ];

    for (platform, extra_args, expected) in cli_cases {
        let root = tempfile::tempdir().expect("tempdir");
        let previous = seed_previous_run(&root.path().join("latest"));
        let mut argv = vec!["hotlap".to_string()];
        push_args_with_out(&mut argv, extra_args, &root.path().join("latest"));

        let cli = Cli::parse_from(argv);
        let error =
            hotlap::run_parsed_cli_with_runner_on_platform(cli, &ForbidBuildAndLaunch, platform)
                .expect_err("expected validation failure")
                .to_string();
        assert!(
            error.contains(expected),
            "platform={platform} args={extra_args:?}: expected `{expected}` in `{error}`"
        );
        assert_previous_run_intact(&previous);
    }
}

#[test]
fn linux_perf_backend_uses_shared_request_validator() {
    use hotlap::backends::linux_perf::LinuxPerfBackend;
    use hotlap::backends::{ProfileRequest, ProfilerBackend};
    use hotlap::cli::{PerfCallGraph, PerfEvent, SymbolizerKind};

    let root = tempfile::tempdir().expect("tempdir");
    let previous = seed_previous_run(&root.path().join("latest"));
    let base = ProfileRequest {
        kind: ProfileKind::Cpu,
        command: Vec::new(),
        out_dir: root.path().join("latest"),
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
        duration_secs: 5,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    };

    let mut invalid_cases = Vec::new();
    let mut mixed = base.clone();
    mixed.pid = Some(99);
    mixed.tids = vec![101];
    invalid_cases.push((mixed, "only one of"));

    let mut zero_tid = base.clone();
    zero_tid.tids = vec![101, 0];
    invalid_cases.push((zero_tid, "positive TIDs"));

    let mut overflow_tid = base.clone();
    overflow_tid.tids = vec![u32::MAX];
    invalid_cases.push((overflow_tid, "positive TIDs"));

    let mut zero_duration = base.clone();
    zero_duration.threads_of_pid = Some(99);
    zero_duration.duration_secs = 0;
    invalid_cases.push((zero_duration, "--duration-secs"));

    invalid_cases.push((base, "requires a workload command"));

    for (req, expected) in invalid_cases {
        let error = LinuxPerfBackend::new(&ForbidBuildAndLaunch)
            .profile(&req)
            .expect_err("expected linux_perf validation failure")
            .to_string();
        assert!(
            error.contains(expected),
            "expected `{expected}` in `{error}`"
        );
        assert_previous_run_intact(&previous);
    }
}

#[test]
fn linux_perf_duration_applies_only_to_attach_targets() {
    use hotlap::backends::linux_perf::LinuxPerfBackend;
    use hotlap::backends::{ProfileRequest, ProfilerBackend};
    use hotlap::cli::{PerfCallGraph, PerfEvent, SymbolizerKind};

    struct MissingToolAfterValidation;
    impl CommandRunner for MissingToolAfterValidation {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            panic!("must not launch `{}`", command.program);
        }

        fn resolve_tool(&self, _: &ToolSpec) -> std::io::Result<ResolvedTool> {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "sentinel missing tool",
            ))
        }
    }

    struct FixedThreadLister;
    impl hotlap::platform::ThreadLister for FixedThreadLister {
        fn thread_ids(&self, _pid: u32) -> std::io::Result<Vec<u32>> {
            Ok(vec![101])
        }
    }

    let root = tempfile::tempdir().expect("tempdir");
    let previous = seed_previous_run(&root.path().join("latest"));
    let base = ProfileRequest {
        kind: ProfileKind::Cpu,
        command: Vec::new(),
        out_dir: root.path().join("latest"),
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
        duration_secs: 5,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    };

    let mut command_duration = base.clone();
    command_duration.command = vec!["true".into()];
    command_duration.duration_secs = 5;
    let error = LinuxPerfBackend::new(&ForbidBuildAndLaunch)
        .profile(&command_duration)
        .expect_err("command-driven linux_perf must reject --duration-secs override")
        .to_string();
    assert!(error.contains("--duration-secs"), "{error}");
    assert_previous_run_intact(&previous);

    for (pid, tids, threads_of_pid) in [
        (Some(99), Vec::new(), None),
        (None, vec![101], None),
        (None, Vec::new(), Some(99)),
    ] {
        let mut attach = base.clone();
        attach.pid = pid;
        attach.tids = tids;
        attach.threads_of_pid = threads_of_pid;
        attach.duration_secs = 5;
        let error =
            LinuxPerfBackend::with_thread_lister(&MissingToolAfterValidation, FixedThreadLister)
                .profile(&attach)
                .expect_err("attach should pass validation and stop at tool resolution")
                .to_string();
        assert!(
            error.contains("sentinel missing tool"),
            "attach mode rejected unexpectedly: {error}"
        );
    }
}

#[test]
fn linux_bpftrace_rejects_zero_duration_before_build_or_launch() {
    let root = tempfile::tempdir().expect("tempdir");
    let out_dir = root.path().join("latest");
    let previous = seed_previous_run(&out_dir);
    let out = out_dir.to_str().expect("out utf8");

    for args in [
        vec![
            "hotlap",
            "offcpu",
            "--offcpu-method",
            "bpftrace",
            "--duration-secs",
            "0",
            "--out",
            out,
            "--",
            "true",
        ],
        vec![
            "hotlap",
            "async",
            "--offcpu-method",
            "bpftrace",
            "--duration-secs",
            "0",
            "--out",
            out,
            "--",
            "true",
        ],
    ] {
        let error = hotlap::run_parsed_cli_with_runner_on_platform(
            Cli::parse_from(args),
            &ForbidBuildAndLaunch,
            "linux",
        )
        .expect_err("zero duration bpftrace must fail")
        .to_string();
        assert!(error.contains("positive"), "{error}");
        assert_previous_run_intact(&previous);
    }
}
