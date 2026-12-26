use std::path::PathBuf;

use clap::Parser;

#[test]
fn version_flags_report_package_version() {
    for flag in ["--version", "-V"] {
        let error = Cli::try_parse_from(["hotlap", flag]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string(),
            concat!("hotlap ", env!("CARGO_PKG_VERSION"), "\n")
        );
        for args in [
            vec!["cargo-hotlap", flag],
            vec!["cargo-hotlap", "hotlap", flag],
        ] {
            let error = hotlap::cargo_cli::CargoCli::try_parse_from(
                hotlap::cargo_cli::normalize_cargo_args(args),
            )
            .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
            assert_eq!(
                error.to_string(),
                concat!("cargo-hotlap ", env!("CARGO_PKG_VERSION"), "\n")
            );
        }
    }
}

#[test]
fn plumbing_imports_scoped_beam_diagnostic_rows() {
    let dir = tempfile::tempdir().unwrap();
    let tprof = dir.path().join("tprof.txt");
    std::fs::write(&tprof, "lists:reverse/1 4 24\n").unwrap();
    let missing_scope = std::process::Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args(["plumbing", "parse", "beam", "tprof", "--mode", "call-count"])
        .arg(&tprof)
        .output()
        .unwrap();
    assert!(!missing_scope.status.success());
    let tprof_out = std::process::Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args([
            "plumbing",
            "parse",
            "beam",
            "tprof",
            "--lab-only",
            "--mode",
            "call-count",
            "--json",
        ])
        .arg(&tprof)
        .output()
        .unwrap();
    assert!(
        tprof_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tprof_out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&tprof_out.stdout).unwrap();
    assert_eq!(report["entries"][0]["calls"], 4);
    assert_eq!(report["entries"][0]["measurement"], 24);

    let lcnt = dir.path().join("lcnt.txt");
    std::fs::write(&lcnt, "run_queue 100 5 700\n").unwrap();
    let lcnt_out = std::process::Command::new(env!("CARGO_BIN_EXE_hotlap"))
        .args(["plumbing", "parse", "beam", "lcnt", "--lab-only", "--json"])
        .arg(&lcnt)
        .output()
        .unwrap();
    assert!(
        lcnt_out.status.success(),
        "{}",
        String::from_utf8_lossy(&lcnt_out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&lcnt_out.stdout).unwrap();
    assert_eq!(report["locks"][0]["tries"], 100);
    assert_eq!(report["locks"][0]["wait_time_us"], 700);
}

#[test]
fn installed_binary_version_flags_report_package_version() {
    for flag in ["--version", "-V"] {
        for (binary, prefix) in [
            (env!("CARGO_BIN_EXE_hotlap"), vec![]),
            (env!("CARGO_BIN_EXE_cargo-hotlap"), vec![]),
            (env!("CARGO_BIN_EXE_cargo-hotlap"), vec!["hotlap"]),
        ] {
            let expected_name = if binary == env!("CARGO_BIN_EXE_hotlap") {
                "hotlap"
            } else {
                "cargo-hotlap"
            };
            let output = std::process::Command::new(binary)
                .args(prefix)
                .arg(flag)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{binary} {flag}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stderr, [] as [u8; 0]);
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                stdout,
                format!("{expected_name} {}\n", env!("CARGO_PKG_VERSION"))
            );
        }
        let binary_dir = std::path::Path::new(env!("CARGO_BIN_EXE_cargo-hotlap"))
            .parent()
            .unwrap();
        let path = std::env::join_paths(
            std::iter::once(binary_dir.to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let output = std::process::Command::new(env!("CARGO"))
            .env("PATH", path)
            .args(["hotlap", flag])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "cargo hotlap {flag}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stderr, [] as [u8; 0]);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("cargo-hotlap {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn cargo_subcommand_help_uses_cargo_invocation_name() {
    for args in [vec!["--help"], vec!["hotlap", "cpu", "--help"]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_cargo-hotlap"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Usage: cargo hotlap"), "{stdout}");
    }
}
use hotlap::cli::{
    Cli, CliCommand, FlamegraphAnalysisMode, ParseCommand, ParseFlamegraphCommand,
    ParseHstlCommand, ParsePerfCommand, PerfCallGraph, PerfEvent, PlumbingCommand, ProfileArgs,
    ProfileKind, RunArgs, SymbolizerKind,
};
use proptest::prelude::*;
use proptest::string::string_regex;

fn profile_kind_from_case(case: u8) -> ProfileKind {
    match case % 5 {
        0 => ProfileKind::Cpu,
        1 => ProfileKind::Memory,
        2 => ProfileKind::Offcpu,
        3 => ProfileKind::Latency,
        _ => ProfileKind::Async,
    }
}

fn perf_event_from_case(case: u8) -> PerfEvent {
    match case % 4 {
        0 => PerfEvent::Default,
        1 => PerfEvent::CpuClock,
        2 => PerfEvent::TaskClock,
        _ => PerfEvent::Cycles,
    }
}

fn perf_call_graph_from_case(case: u8) -> PerfCallGraph {
    match case % 2 {
        0 => PerfCallGraph::Fp,
        _ => PerfCallGraph::Dwarf,
    }
}

fn run_args_for_property(
    no_symbols: bool,
    frequency: u32,
    event: PerfEvent,
    call_graph: PerfCallGraph,
    duration_secs: u32,
    command: Vec<String>,
) -> RunArgs {
    RunArgs {
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
        beam_sidecar: None,
        with_os_threads: false,
        out: Some(PathBuf::from("runs/out")),
        name: Some("named-run".to_string()),
        json: true,
        no_symbols,
        symbolizer: SymbolizerKind::RustAddr2line,
        frequency,
        event,
        call_graph,
        pid: None,
        tids: Vec::new(),
        threads_of_pid: None,
        duration_secs,
        command,
    }
}

#[test]
fn parses_profile_defaults() {
    let cli = Cli::parse_from(["hotlap", "profile", "--", "true"]);

    match cli.command {
        CliCommand::Profile(profile) => {
            assert_eq!(profile.kind, ProfileKind::Cpu);
            assert_eq!(profile.out, None);
            assert_eq!(profile.name, None);
            assert!(!profile.json);
            assert!(!profile.no_symbols);
            assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
            assert_eq!(profile.frequency, 997);
            assert_eq!(profile.event, PerfEvent::Default);
            assert_eq!(profile.call_graph, PerfCallGraph::Dwarf);
            assert_eq!(profile.command, vec!["true"]);
        }
        other => panic!("expected profile command, got {other:?}"),
    }
}

#[test]
fn profile_invocation_defaults_cpu_symbols_on() {
    let cli = Cli::parse_from(["hotlap", "profile", "--", "true"]);

    let profile = cli
        .command
        .profile_invocation()
        .expect("profile invocation");

    assert_eq!(profile.kind, ProfileKind::Cpu);
    assert!(profile.symbols);
    assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
}

#[test]
fn profile_invocation_defaults_offcpu_symbols_on() {
    let cli = Cli::parse_from(["hotlap", "profile", "--kind", "offcpu", "--", "true"]);

    let profile = cli
        .command
        .profile_invocation()
        .expect("profile invocation");

    assert_eq!(profile.kind, ProfileKind::Offcpu);
    assert!(profile.symbols);
    assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
}

#[test]
fn profile_invocation_keeps_memory_symbols_off_by_default() {
    let cli = Cli::parse_from(["hotlap", "profile", "--kind", "memory", "--", "true"]);

    let profile = cli
        .command
        .profile_invocation()
        .expect("profile invocation");

    assert_eq!(profile.kind, ProfileKind::Memory);
    assert!(!profile.symbols);
    assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
}

#[test]
fn dwarf_call_graph_matches_cargo_flamegraph_record_argument() {
    assert_eq!(PerfCallGraph::Dwarf.to_string(), "dwarf,64000");
}

#[test]
fn parses_profile_options() {
    let cli = Cli::parse_from([
        "hotlap",
        "profile",
        "--kind",
        "memory",
        "--out",
        "runs/h",
        "--name",
        "heap-run",
        "--json",
        "--symbolizer",
        "rust-addr2line",
        "--frequency",
        "199",
        "--event",
        "cycles",
        "--call-graph",
        "dwarf",
        "--",
        "cargo",
        "check",
    ]);

    match cli.command {
        CliCommand::Profile(profile) => {
            assert_eq!(profile.kind, ProfileKind::Memory);
            assert_eq!(profile.out, Some(PathBuf::from("runs/h")));
            assert_eq!(profile.name.as_deref(), Some("heap-run"));
            assert!(profile.json);
            assert!(!profile.no_symbols);
            assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
            assert_eq!(profile.frequency, 199);
            assert_eq!(profile.event, PerfEvent::Cycles);
            assert_eq!(profile.call_graph, PerfCallGraph::Dwarf);
            assert_eq!(profile.command, vec!["cargo", "check"]);
        }
        other => panic!("expected profile command, got {other:?}"),
    }
}

#[test]
fn parses_profile_kind_aliases_from_plan() {
    let heap = Cli::parse_from(["hotlap", "profile", "--kind", "heap", "--", "true"]);
    let syscalls = Cli::parse_from(["hotlap", "profile", "--kind", "syscalls", "--", "true"]);

    assert_eq!(
        heap.command
            .profile_invocation()
            .expect("heap invocation")
            .kind,
        ProfileKind::Memory
    );
    assert_eq!(
        syscalls
            .command
            .profile_invocation()
            .expect("syscalls invocation")
            .kind,
        ProfileKind::Latency
    );
}

#[test]
fn parses_profile_process_attach_options() {
    let cli = Cli::parse_from(["hotlap", "profile", "--pid", "99", "--duration-secs", "15"]);

    match cli.command {
        CliCommand::Profile(profile) => {
            assert_eq!(profile.pid, Some(99));
            assert_eq!(profile.tids, [] as [u32; 0]);
            assert_eq!(profile.duration_secs, 15);
            assert_eq!(profile.command, [] as [std::string::String; 0]);
        }
        other => panic!("expected profile command, got {other:?}"),
    }
}

#[test]
fn parses_profile_thread_attach_options() {
    let cli = Cli::parse_from([
        "hotlap",
        "profile",
        "--tid",
        "101,102",
        "--tid",
        "103",
        "--duration-secs",
        "5",
    ]);

    match cli.command {
        CliCommand::Profile(profile) => {
            assert_eq!(profile.pid, None);
            assert_eq!(profile.tids, vec![101, 102, 103]);
            assert_eq!(profile.duration_secs, 5);
            assert_eq!(profile.command, [] as [std::string::String; 0]);
        }
        other => panic!("expected profile command, got {other:?}"),
    }
}

#[test]
fn parses_profile_threads_of_pid_option() {
    let cli = Cli::parse_from([
        "hotlap",
        "profile",
        "--threads-of-pid",
        "99",
        "--duration-secs",
        "10",
    ]);

    match cli.command {
        CliCommand::Profile(profile) => {
            assert_eq!(profile.pid, None);
            assert_eq!(profile.threads_of_pid, Some(99));
            assert_eq!(profile.tids, [] as [u32; 0]);
            assert_eq!(profile.duration_secs, 10);
            assert_eq!(profile.command, [] as [std::string::String; 0]);
        }
        other => panic!("expected profile command, got {other:?}"),
    }
}

#[test]
fn rejects_conflicting_attach_targets() {
    let pid_and_tid = Cli::try_parse_from(["hotlap", "profile", "--pid", "99", "--tid", "101"]);
    assert!(pid_and_tid.is_err());

    let pid_and_threads =
        Cli::try_parse_from(["hotlap", "profile", "--pid", "99", "--threads-of-pid", "99"]);
    assert!(pid_and_threads.is_err());

    let tid_and_threads = Cli::try_parse_from([
        "hotlap",
        "profile",
        "--tid",
        "101",
        "--threads-of-pid",
        "99",
    ]);
    assert!(tid_and_threads.is_err());
}

#[test]
fn top_level_cpu_accepts_threads_of_pid() {
    let cli = Cli::parse_from([
        "hotlap",
        "cpu",
        "--threads-of-pid",
        "99",
        "--duration-secs",
        "10",
    ]);

    let profile = cli
        .command
        .profile_invocation()
        .expect("profile invocation");
    assert_eq!(profile.kind, ProfileKind::Cpu);
    assert_eq!(profile.threads_of_pid, Some(99));
    assert_eq!(profile.duration_secs, 10);
    assert_eq!(profile.command, [] as [std::string::String; 0]);
}

#[test]
fn parses_top_level_profiler_commands() {
    let cases = [
        ("memory", ProfileKind::Memory),
        ("heap", ProfileKind::Memory),
        ("cpu", ProfileKind::Cpu),
        ("offcpu", ProfileKind::Offcpu),
        ("latency", ProfileKind::Latency),
        ("syscalls", ProfileKind::Latency),
        ("async", ProfileKind::Async),
    ];

    for (verb, kind) in cases {
        let cli = Cli::parse_from(["hotlap", verb, "--", "cargo", "check"]);

        let command = cli.command;
        let profile = command
            .profile_invocation()
            .unwrap_or_else(|| panic!("expected profile invocation for {verb}"));
        assert_eq!(profile.kind, kind, "verb {verb}");
        assert_eq!(
            profile.symbols,
            matches!(
                kind,
                ProfileKind::Cpu | ProfileKind::Offcpu | ProfileKind::Async
            ),
            "verb {verb}"
        );
        assert_eq!(
            profile.symbolizer,
            SymbolizerKind::RustAddr2line,
            "verb {verb}"
        );
        assert_eq!(profile.frequency, 997, "verb {verb}");
        assert_eq!(profile.event, PerfEvent::Default, "verb {verb}");
        assert_eq!(profile.call_graph, PerfCallGraph::Dwarf, "verb {verb}");
        assert_eq!(profile.command, vec!["cargo", "check"]);
    }

    let cpu = Cli::parse_from([
        "hotlap",
        "cpu",
        "--no-symbols",
        "--symbolizer",
        "rust-addr2line",
        "--frequency",
        "199",
        "--event",
        "task-clock",
        "--call-graph",
        "dwarf",
        "--",
        "cargo",
        "check",
    ]);
    let profile = cpu
        .command
        .profile_invocation()
        .expect("expected profile invocation");
    assert!(!profile.symbols);
    assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
    assert_eq!(profile.frequency, 199);
    assert_eq!(profile.event, PerfEvent::TaskClock);
    assert_eq!(profile.call_graph, PerfCallGraph::Dwarf);
}

#[test]
fn parses_plumbing_fold_and_summarize_commands() {
    let fold = Cli::parse_from(["hotlap", "plumbing", "fold", "perf.data"]);
    assert!(
        matches!(fold.command, CliCommand::Plumbing { command: PlumbingCommand::Fold(command) } if command.input == std::path::Path::new("perf.data") && command.count_periods && command.count_periods_enabled())
    );

    let weighted_fold =
        Cli::parse_from(["hotlap", "plumbing", "fold", "--count-periods", "perf.data"]);
    assert!(
        matches!(weighted_fold.command, CliCommand::Plumbing { command: PlumbingCommand::Fold(command) } if command.input == std::path::Path::new("perf.data") && command.count_periods && command.count_periods_enabled() && command.symbols)
    );

    let unweighted_fold = Cli::parse_from([
        "hotlap",
        "plumbing",
        "fold",
        "--no-count-periods",
        "perf.data",
    ]);
    assert!(
        matches!(unweighted_fold.command, CliCommand::Plumbing { command: PlumbingCommand::Fold(command) } if command.input == std::path::Path::new("perf.data") && !command.count_periods_enabled())
    );

    let symbolized_fold = Cli::parse_from(["hotlap", "plumbing", "fold", "perf.data"]);
    assert!(
        matches!(symbolized_fold.command, CliCommand::Plumbing { command: PlumbingCommand::Fold(command) } if command.input == std::path::Path::new("perf.data") && command.symbols && command.symbolizer == SymbolizerKind::RustAddr2line)
    );

    let rust_symbolized_fold = Cli::parse_from([
        "hotlap",
        "plumbing",
        "fold",
        "--no-symbols",
        "--symbolizer",
        "rust-addr2line",
        "perf.data",
    ]);
    assert!(
        matches!(rust_symbolized_fold.command, CliCommand::Plumbing { command: PlumbingCommand::Fold(command) } if command.input == std::path::Path::new("perf.data") && !command.symbols && command.symbolizer == SymbolizerKind::RustAddr2line)
    );

    let perf_script = Cli::parse_from([
        "hotlap",
        "plumbing",
        "perf-script",
        "--no-symbols",
        "perf.data",
    ]);
    assert!(
        matches!(perf_script.command, CliCommand::Plumbing { command: PlumbingCommand::PerfScript(command) } if command.input == std::path::Path::new("perf.data") && !command.symbols && command.symbolizer == SymbolizerKind::RustAddr2line)
    );

    let summarize = Cli::parse_from(["hotlap", "plumbing", "summarize", "--json", "run-dir"]);
    assert!(
        matches!(summarize.command, CliCommand::Plumbing { command: PlumbingCommand::Summarize(command) } if command.json && command.artifact_dir == std::path::Path::new("run-dir"))
    );
}

#[test]
fn rejects_removed_dev_helper_plumbing_commands() {
    let bench = Cli::try_parse_from(["hotlap", "plumbing", "bench"]);
    let precommit = Cli::try_parse_from(["hotlap", "plumbing", "precommit"]);

    assert!(bench.is_err());
    assert!(precommit.is_err());
}

#[test]
fn parses_plumbing_flamegraph_commands() {
    let flamegraph = Cli::parse_from([
        "hotlap",
        "plumbing",
        "flamegraph",
        "perf.data",
        "-o",
        "out.svg",
    ]);
    assert!(
        matches!(flamegraph.command, CliCommand::Plumbing { command: PlumbingCommand::Flamegraph(command) } if command.input == std::path::Path::new("perf.data") && command.output.as_deref() == Some(std::path::Path::new("out.svg")) && command.symbols)
    );

    let symbolized_flamegraph = Cli::parse_from(["hotlap", "plumbing", "flamegraph", "perf.data"]);
    assert!(
        matches!(symbolized_flamegraph.command, CliCommand::Plumbing { command: PlumbingCommand::Flamegraph(command) } if command.input == std::path::Path::new("perf.data") && command.symbols && command.symbolizer == SymbolizerKind::RustAddr2line)
    );

    let rust_symbolized_flamegraph = Cli::parse_from([
        "hotlap",
        "plumbing",
        "flamegraph",
        "--no-symbols",
        "--symbolizer",
        "rust-addr2line",
        "perf.data",
    ]);
    assert!(
        matches!(rust_symbolized_flamegraph.command, CliCommand::Plumbing { command: PlumbingCommand::Flamegraph(command) } if command.input == std::path::Path::new("perf.data") && !command.symbols && command.symbolizer == SymbolizerKind::RustAddr2line)
    );
}

#[test]
fn parses_plumbing_parse_commands() {
    let flamegraph_analysis = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "flamegraph",
        "top",
        "--json",
        "--limit",
        "12",
        "--min-percent",
        "0.5",
        "flamegraph.svg",
    ]);
    match flamegraph_analysis.command {
        CliCommand::Plumbing {
            command:
                PlumbingCommand::Parse {
                    command:
                        ParseCommand::Flamegraph {
                            command: ParseFlamegraphCommand::Top(command),
                        },
                },
        } => {
            let analyze = command.analyze_args();
            assert!(analyze.json);
            assert_eq!(analyze.mode, FlamegraphAnalysisMode::Top);
            assert_eq!(analyze.limit, 12);
            assert!((analyze.min_percent - 0.5).abs() < f64::EPSILON);
            assert_eq!(analyze.input, std::path::Path::new("flamegraph.svg"));
        }
        other => panic!("expected plumbing parse flamegraph top command, got {other:?}"),
    }

    let flamegraph_diff = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "flamegraph",
        "diff",
        "before.svg",
        "after.svg",
    ]);
    assert!(
        matches!(flamegraph_diff.command, CliCommand::Plumbing { command: PlumbingCommand::Parse { command: ParseCommand::Flamegraph { command: ParseFlamegraphCommand::Diff(command) } } } if command.before == std::path::Path::new("before.svg") && command.after == std::path::Path::new("after.svg"))
    );

    let perfdata_analysis = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "perf",
        "summary",
        "--json",
        "--limit",
        "20",
        "perf.data",
    ]);
    assert!(
        matches!(perfdata_analysis.command, CliCommand::Plumbing { command: PlumbingCommand::Parse { command: ParseCommand::Perf { command: ParsePerfCommand::Summary(command) } } } if command.json && command.limit == 20 && command.input == std::path::Path::new("perf.data"))
    );

    let hstl_summary = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "hstl",
        "summary",
        "--json",
        "--limit",
        "10",
        "--threshold-ns",
        "500000,2000000",
        "profile.raw.task-stitch.hstl",
    ]);
    assert!(
        matches!(hstl_summary.command, CliCommand::Plumbing { command: PlumbingCommand::Parse { command: ParseCommand::Hstl { command: ParseHstlCommand::Summary(ref command) } } } if command.json && command.limit == 10 && command.thresholds_ns == vec![500_000, 2_000_000] && command.input == std::path::Path::new("profile.raw.task-stitch.hstl"))
    );

    let stitch_alias = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "stitch",
        "summary",
        "stitch.jsonl",
    ]);
    assert!(
        matches!(stitch_alias.command, CliCommand::Plumbing { command: PlumbingCommand::Parse { command: ParseCommand::Hstl { command: ParseHstlCommand::Summary(ref command) } } } if !command.json && command.limit == 25 && command.thresholds_ns.is_empty() && command.input == std::path::Path::new("stitch.jsonl"))
    );
}

#[test]
fn fold_xctrace_pid_conflicts_with_count_period_flags() {
    assert!(
        Cli::try_parse_from(["hotlap", "plumbing", "fold", "--xctrace-pid", "42", "x.xml"]).is_ok()
    );
    assert!(
        Cli::try_parse_from([
            "hotlap",
            "plumbing",
            "fold",
            "--xctrace-pid",
            "42",
            "--count-periods",
            "x.xml",
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "hotlap",
            "plumbing",
            "fold",
            "--xctrace-pid",
            "42",
            "--no-count-periods",
            "x.xml",
        ])
        .is_err()
    );
}

#[test]
fn parse_flamegraph_analyze_args_match_execution_defaults() {
    let search = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "flamegraph",
        "search",
        "graph.svg",
        "work",
    ]);
    let CliCommand::Plumbing {
        command:
            PlumbingCommand::Parse {
                command:
                    ParseCommand::Flamegraph {
                        command: ParseFlamegraphCommand::Search(search),
                    },
            },
    } = search.command
    else {
        panic!("expected search");
    };
    let args = search.analyze_args();
    assert_eq!(args.limit, usize::MAX);
    assert!(args.min_percent.abs() < f64::EPSILON);

    let syscalls = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "flamegraph",
        "syscalls",
        "graph.svg",
    ]);
    let CliCommand::Plumbing {
        command:
            PlumbingCommand::Parse {
                command:
                    ParseCommand::Flamegraph {
                        command: ParseFlamegraphCommand::Syscalls(syscalls),
                    },
            },
    } = syscalls.command
    else {
        panic!("expected syscalls");
    };
    let args = syscalls.analyze_args();
    assert_eq!(args.limit, usize::MAX);
    assert!(args.min_percent.abs() < f64::EPSILON);

    let diff = Cli::parse_from([
        "hotlap",
        "plumbing",
        "parse",
        "flamegraph",
        "diff",
        "--min-percent",
        "0.25",
        "before.svg",
        "after.svg",
    ]);
    let CliCommand::Plumbing {
        command:
            PlumbingCommand::Parse {
                command:
                    ParseCommand::Flamegraph {
                        command: ParseFlamegraphCommand::Diff(diff),
                    },
            },
    } = diff.command
    else {
        panic!("expected diff");
    };
    let args = diff.analyze_args();
    assert_eq!(args.limit, usize::MAX);
    assert!((args.min_percent - 0.25).abs() < f64::EPSILON);
}

#[test]
fn cli_command_requests_json_covers_all_json_commands() {
    for args in [
        vec!["hotlap", "cpu", "--json", "--", "true"],
        vec!["hotlap", "analyze", "graph.svg", "--json"],
        vec!["hotlap", "plumbing", "summarize", "--json", "run-dir"],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "perf",
            "summary",
            "--json",
            "perf.data",
        ],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "hstl",
            "summary",
            "--json",
            "stitch.hstl",
        ],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "flamegraph",
            "top",
            "--json",
            "graph.svg",
        ],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "flamegraph",
            "search",
            "--json",
            "graph.svg",
            "work",
        ],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "flamegraph",
            "syscalls",
            "--json",
            "graph.svg",
        ],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "flamegraph",
            "summary",
            "--json",
            "graph.svg",
        ],
        vec![
            "hotlap",
            "plumbing",
            "parse",
            "flamegraph",
            "diff",
            "--json",
            "a.svg",
            "b.svg",
        ],
    ] {
        let cli = Cli::parse_from(&args);
        assert!(cli.command.requests_json(), "expected json for {args:?}");
    }

    for args in [
        vec!["hotlap", "cpu", "--", "true", "--json"],
        vec!["hotlap", "analyze", "graph.svg"],
        vec!["hotlap", "plumbing", "summarize", "run-dir"],
        vec!["hotlap", "plumbing", "fold", "perf.data"],
    ] {
        let cli = Cli::parse_from(&args);
        assert!(
            !cli.command.requests_json(),
            "expected non-json for {args:?}"
        );
    }
}

#[test]
fn rejects_removed_top_level_plumbing_commands() {
    assert!(Cli::try_parse_from(["hotlap", "fold", "perf.data"]).is_err());
    assert!(Cli::try_parse_from(["hotlap", "flamegraph", "perf.data"]).is_err());
    assert!(Cli::try_parse_from(["hotlap", "summarize", "run-dir"]).is_err());
    assert!(Cli::try_parse_from(["hotlap", "analyze-flamegraph", "graph.svg"]).is_err());
    assert!(Cli::try_parse_from(["hotlap", "analyze-perfdata", "perf.data"]).is_err());
}

proptest! {
    #[test]
    fn property_profile_command_invocation_preserves_generated_fields(
        profile_kind_case in any::<u8>(),
        no_symbols in any::<bool>(),
        frequency in 1_u32..20_000,
        perf_event_case in any::<u8>(),
        call_graph_case in any::<u8>(),
        duration_secs in 0_u32..10_000,
        command in prop::collection::vec(
            string_regex("[A-Za-z0-9][A-Za-z0-9._/-]{0,15}").expect("valid command-arg regex"),
            1..4,
        ),
    ) {
        let kind = profile_kind_from_case(profile_kind_case);
        let event = perf_event_from_case(perf_event_case);
        let call_graph = perf_call_graph_from_case(call_graph_case);
        let cli_command = CliCommand::Profile(ProfileArgs {
            offcpu_method: None,
            async_backend: None,
            tokio_console_addr: None,
            beam_sidecar: None,
            with_os_threads: false,
            kind,
            out: Some(PathBuf::from("runs/out")),
            name: Some("named-run".to_string()),
            json: true,
            no_symbols,
            symbolizer: SymbolizerKind::RustAddr2line,
            frequency,
            event,
            call_graph,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs,
            command: command.clone(),
        });

        let profile = cli_command.profile_invocation().expect("profile invocation");

        prop_assert_eq!(profile.kind, kind);
        prop_assert_eq!(profile.out, Some(PathBuf::from("runs/out")));
        prop_assert_eq!(profile.name.as_deref(), Some("named-run"));
        prop_assert!(profile.json);
        prop_assert_eq!(
            profile.symbols,
            !no_symbols
                && matches!(
                    kind,
                    ProfileKind::Cpu | ProfileKind::Offcpu | ProfileKind::Async
                )
        );
        prop_assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
        prop_assert_eq!(profile.frequency, frequency);
        prop_assert_eq!(profile.event, event);
        prop_assert_eq!(profile.call_graph, call_graph);
        prop_assert_eq!(profile.duration_secs, duration_secs);
        prop_assert_eq!(profile.command, command);
        prop_assert_eq!(profile.pid, None);
        prop_assert!(profile.tids.is_empty());
        prop_assert_eq!(profile.threads_of_pid, None);
    }

    #[test]
    fn property_top_level_profile_commands_map_to_expected_kind(
        kind_case in 0_u8..5,
        no_symbols in any::<bool>(),
        frequency in 1_u32..20_000,
        perf_event_case in any::<u8>(),
        call_graph_case in any::<u8>(),
        duration_secs in 0_u32..10_000,
        command in prop::collection::vec(
            string_regex("[A-Za-z0-9][A-Za-z0-9._/-]{0,15}").expect("valid top-level command-arg regex"),
            1..4,
        ),
    ) {
        let event = perf_event_from_case(perf_event_case);
        let call_graph = perf_call_graph_from_case(call_graph_case);
        let cli_command = match kind_case {
            0 => CliCommand::Memory(run_args_for_property(
                no_symbols,
                frequency,
                event,
                call_graph,
                duration_secs,
                command.clone(),
            )),
            1 => CliCommand::Cpu(run_args_for_property(
                no_symbols,
                frequency,
                event,
                call_graph,
                duration_secs,
                command.clone(),
            )),
            2 => CliCommand::Offcpu(run_args_for_property(
                no_symbols,
                frequency,
                event,
                call_graph,
                duration_secs,
                command.clone(),
            )),
            3 => CliCommand::Latency(run_args_for_property(
                no_symbols,
                frequency,
                event,
                call_graph,
                duration_secs,
                command.clone(),
            )),
            _ => CliCommand::Async(run_args_for_property(
                no_symbols,
                frequency,
                event,
                call_graph,
                duration_secs,
                command.clone(),
            )),
        };

        let profile = cli_command.profile_invocation().expect("profile invocation");
        let expected_kind = match kind_case {
            0 => ProfileKind::Memory,
            1 => ProfileKind::Cpu,
            2 => ProfileKind::Offcpu,
            3 => ProfileKind::Latency,
            _ => ProfileKind::Async,
        };

        prop_assert_eq!(profile.kind, expected_kind);
        prop_assert_eq!(profile.out, Some(PathBuf::from("runs/out")));
        prop_assert_eq!(profile.name.as_deref(), Some("named-run"));
        prop_assert!(profile.json);
        prop_assert_eq!(
            profile.symbols,
            !no_symbols
                && matches!(
                    expected_kind,
                    ProfileKind::Cpu | ProfileKind::Offcpu | ProfileKind::Async
                )
        );
        prop_assert_eq!(profile.symbolizer, SymbolizerKind::RustAddr2line);
        prop_assert_eq!(profile.frequency, frequency);
        prop_assert_eq!(profile.event, event);
        prop_assert_eq!(profile.call_graph, call_graph);
        prop_assert_eq!(profile.duration_secs, duration_secs);
        prop_assert_eq!(profile.command, command);
    }
}

#[test]
fn boolean_pair_flags_honor_last_flag_order() {
    let cases = [
        (vec!["hotlap", "plumbing", "fold", "perf.data"], true, true),
        (
            vec!["hotlap", "plumbing", "fold", "--no-inline", "perf.data"],
            false,
            true,
        ),
        (
            vec![
                "hotlap",
                "plumbing",
                "fold",
                "--no-inline",
                "--inline",
                "perf.data",
            ],
            true,
            true,
        ),
        (
            vec![
                "hotlap",
                "plumbing",
                "fold",
                "--inline",
                "--no-inline",
                "perf.data",
            ],
            false,
            true,
        ),
        (
            vec![
                "hotlap",
                "plumbing",
                "fold",
                "--no-count-periods",
                "perf.data",
            ],
            true,
            false,
        ),
        (
            vec![
                "hotlap",
                "plumbing",
                "fold",
                "--no-count-periods",
                "--count-periods",
                "perf.data",
            ],
            true,
            true,
        ),
        (
            vec![
                "hotlap",
                "plumbing",
                "fold",
                "--count-periods",
                "--no-count-periods",
                "perf.data",
            ],
            true,
            false,
        ),
    ];
    for (args, expected_inline, expected_count_periods) in cases {
        let cli = Cli::parse_from(args.clone());
        match cli.command {
            CliCommand::Plumbing {
                command: PlumbingCommand::Fold(fold),
            } => {
                assert_eq!(fold.inline_frames.enabled(), expected_inline, "{args:?}");
                assert_eq!(
                    fold.count_periods_enabled(),
                    expected_count_periods,
                    "{args:?}"
                );
            }
            other => panic!("unexpected command for {args:?}: {other:?}"),
        }
    }
}

#[test]
fn plumbing_parse_flamegraph_validates_min_percent() {
    for bad in ["-1", "101", "NaN", "inf"] {
        assert!(
            Cli::try_parse_from([
                "hotlap",
                "plumbing",
                "parse",
                "flamegraph",
                "top",
                "--min-percent",
                bad,
                "profile.svg",
            ])
            .is_err(),
            "top should reject min-percent={bad}"
        );
        assert!(
            Cli::try_parse_from([
                "hotlap",
                "plumbing",
                "parse",
                "flamegraph",
                "diff",
                "--min-percent",
                bad,
                "before.svg",
                "after.svg",
            ])
            .is_err(),
            "diff should reject min-percent={bad}"
        );
    }
}
