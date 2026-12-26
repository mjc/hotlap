use std::path::Path;
use std::sync::Mutex;

use hotlap::analysis::{
    AnalysisCapabilities, AnalysisSource, analyze_callers_folded, analyze_callers_input,
    analyze_input, render_callers_report, validate_diff_compatibility,
};
use hotlap::backends::macos_xctrace::MacosXctraceBackend;
use hotlap::backends::offcpu::{OffcpuBackend, OffcpuMethod};
use hotlap::backends::strace::{StraceBackend, build_strace_command};
use hotlap::backends::{ProfileRequest, ProfilerBackend};
use hotlap::beam::capture::{
    BEAM_SIDECAR_SCHEMA_VERSION, BeamCodeEpoch, BeamMetricKind, BeamNodeIdentity,
    BeamSchedulerClass, BeamSeriesMeta, BeamStratum,
};
use hotlap::beam::diagnostics::{
    CollectorAvailabilitySummary, CollectorDataBasis, CorrelationError, ProcessObservation,
    RequestSpan, SchedulingObservationKind, TprofMode, WakeRunEvent, WakeRunEventKind,
    WakeToRunError, correlate_request_spans, measure_wake_to_run_delays, parse_lcnt_reader,
    parse_tprof_reader,
};
use hotlap::capture::{
    CAPTURE_SCHEMA_VERSION, CaptureRecord, ClockDomain, CollectionMethod, CollectorSource,
    CoverageInfo, CoverageStatus, ExecutionUnit, MeasurementQuantity, MeasurementSeries,
    MeasurementUnit, ProcessLifetime, StackCaptureMode, StackInfo, SymbolizationState, TimeWindow,
    Uncertainty,
};
use hotlap::cli::{Cli, PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind};
use hotlap::flamegraph::{
    BuiltinFlamegraphRenderer, MultiLaneFlamegraphRequest, render::FlamegraphLane,
};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use serde_json::Value;

// --- Anonymized real OTP 29.1.1 (erts 17.1, tools-4.2.3) tprof & lcnt fixtures ---

const OTP29_TPROF_CALL_TIME: &str = "\n\
****** Process <0.83.0>  --  100.00% of total *** \n\
FUNCTION                             CALLS  TIME (us)  PER CALL  [    %]\n\
'Elixir.MyApp.Orders':handle_call/3      4        120     30.00  [14.08]\n\
'my mod':'my fun'/1                     10        500     50.00  [58.69]\n\
erl_eval:'-expr/6-fun-7-'/1              1          2      2.00  [ 0.23]\n\
lists:seq_loop/3                      1251        202      0.16  [23.71]\n\
lists:sum/2                           5001        225      0.04  [26.41]\n\
                                                 1049            [100.0]\n";

const OTP29_TPROF_CALL_COUNT: &str = "\
FUNCTION                             CALLS  [    %]\n\
'Elixir.MyApp.Orders':handle_call/3      4  [ 0.06]\n\
'my mod':'my fun'/1                     10  [ 0.16]\n\
erl_eval:'-expr/6-fun-7-'/1              1  [ 0.02]\n\
lists:seq_loop/3                      1251  [19.96]\n\
lists:sum/2                           5001  [79.80]\n\
                                            [100.0]\n";

const OTP29_TPROF_CALL_MEMORY: &str = "\n\
****** Process <0.87.0>  --  100.00% of total *** \n\
FUNCTION                             CALLS  WORDS  PER CALL  [    %]\n\
'Elixir.MyApp.Orders':handle_call/3      4     64     16.00  [ 0.62]\n\
'my mod':'my fun'/1                     10    320     32.00  [ 3.08]\n\
lists:seq_loop/3                      1251  10000      7.99  [96.30]\n\
                                            10384            [100.0]\n";

const OTP29_LCNT_DEFAULT: &str = "\
      lock  id  #tries  #collisions  collisions [%]  time [us]  duration [%]\n\
     ----- --- ------- ------------ --------------- ---------- -------------\n\
 proc_main   1   12000          320          2.6667       4500        0.4500\n\
   ets_tab   1    5000           50          1.0000        900        0.0900\n";

const OTP29_LCNT_WITH_TYPE_AND_HIST: &str = "\
      lock  id     type  #tries  #collisions  collisions [%]  time [us]  duration [%] histogram [log2(us)] \n\
     ----- ---    ----- ------- ------------ --------------- ---------- ------------- ---------------------  \n\
 proc_main   1 rw_mutex   12000          320          2.6667       4500        0.4500 | xX |             \n\
   ets_tab   1    mutex    5000           50          1.0000        900        0.0900 | X  |             \n";

fn beam_meta(incarnation: &str) -> BeamSeriesMeta {
    BeamSeriesMeta {
        schema_version: BEAM_SIDECAR_SCHEMA_VERSION,
        runtime_source: "hotlap_beam".to_owned(),
        metric_kind: BeamMetricKind::Counter,
        node: BeamNodeIdentity {
            node_name: Some("node_a@localhost".to_owned()),
            exec_incarnation: incarnation.to_owned(),
            os_pid: Some(4242),
            os_start_ns: Some(100),
            otp_release: Some("29".to_owned()),
            erts_version: Some("17.1".to_owned()),
            jit_mode: Some("jit:ns".to_owned()),
        },
        scheduler_class: Some(BeamSchedulerClass::Normal),
        stratum: BeamStratum::AllProcesses,
        code_epoch: Some(BeamCodeEpoch {
            module: "orders".to_owned(),
            version: Some("1".to_owned()),
            md5_hex: Some("0123456789abcdef".to_owned()),
        }),
        shared_owner_group: None,
        relabeled_jit: false,
        unknown_fields: Vec::new(),
    }
}

fn beam_capture(
    lane_id: &str,
    quantity: MeasurementQuantity,
    unit: MeasurementUnit,
    total: u64,
    meta: BeamSeriesMeta,
) -> CaptureRecord {
    CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: format!("cap-{lane_id}"),
        name: Some("beam-offline".to_owned()),
        command: vec!["erl".to_owned(), "-noshell".to_owned()],
        cwd: None,
        platform: "macos".to_owned(),
        started_at_unix_ms: 1_700_000_000_000,
        ended_at_unix_ms: Some(1_700_000_005_000),
        exit_status: Some(0),
        record_target: "beam_sidecar".to_owned(),
        series: vec![MeasurementSeries {
            id: lane_id.to_owned(),
            quantity,
            unit,
            method: CollectionMethod::Sampled {
                mechanism: "beam_sidecar".to_owned(),
                frequency_hz: Some(250),
                interval_ns: None,
            },
            source: CollectorSource {
                collector: "hotlap_beam".to_owned(),
                backend: None,
                runtime: Some("beam".to_owned()),
                scope: Some("process".to_owned()),
                event: Some(lane_id.to_owned()),
                tool_version: Some("0.1.0".to_owned()),
            },
            window: TimeWindow {
                start_ns: Some(1_000),
                end_ns: Some(6_000),
                started_at_unix_ms: None,
                ended_at_unix_ms: None,
            },
            clock: ClockDomain::Monotonic {
                source: Some("clock_monotonic".to_owned()),
            },
            process: ProcessLifetime {
                lifetime_id: Some("beam-pid-4242-start-100".to_owned()),
                pid: Some(4242),
                ppid: Some(1),
                executable: Some("/usr/bin/beam.smp".to_owned()),
                start_ns: Some(100),
                exit_ns: None,
                exit_status: None,
            },
            execution_unit: ExecutionUnit::ProcessWide,
            stack: StackInfo {
                mode: StackCaptureMode::RuntimeFrames,
                symbolized: SymbolizationState::Complete,
                notes: Vec::new(),
            },
            uncertainty: Uncertainty::SampledInterval {
                nominal_period: Some(4_000_000),
                relative_error_bound: None,
            },
            coverage: CoverageInfo {
                status: CoverageStatus::Complete,
                observed_records: Some(total),
                dropped_records: Some(0),
                unresolved_frames: Some(0),
                total_value: Some(total),
                notes: Vec::new(),
            },
            raw_refs: Vec::new(),
            observations: Vec::new(),
            beam: Some(meta),
        }],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    }
}

fn write_beam_capture_dir(
    root: &Path,
    lane_id: &str,
    folded_file: &str,
    folded_content: &str,
    record: &CaptureRecord,
    join_status: Option<&str>,
) {
    let beam_dir = root.join("beam");
    std::fs::create_dir_all(&beam_dir).unwrap();
    std::fs::write(beam_dir.join(folded_file), folded_content).unwrap();
    std::fs::write(
        beam_dir.join("capture.json"),
        record.to_json_pretty().unwrap(),
    )
    .unwrap();
    if let Some(status) = join_status {
        std::fs::write(beam_dir.join("join-status.txt"), status).unwrap();
    }
    let _ = lane_id;
}

#[test]
fn analyze_callers_aggregates_direct_callers_paths_recursion_and_self_mode() {
    let folded = "\
root;caller_a;target 50
root;caller_b;target;child 20
root;caller_a;target;caller_a;target 10
target;leaf 10
other;work 10
";
    let mut source = AnalysisSource::standalone_folded(Path::new("cpu.folded"));
    source.unit = "nanoseconds".to_owned();
    source.quantity = "cpu_time".to_owned();

    // Inclusive mode: matches all 4 stacks containing `target` (90 / 100 ns).
    // Recursive stack counts `caller_a` once (50 + 10 = 60, never 70) and preserves denominator 100.
    let report = analyze_callers_folded(
        folded,
        source.clone(),
        AnalysisCapabilities::standalone_folded(),
        "TARGET",
        false,
        10,
        0.0,
    )
    .unwrap();
    assert_eq!(report.total_samples, 100);
    assert_eq!(report.matched_samples, 90);
    assert!((report.matched_percent - 90.0).abs() < f64::EPSILON);
    assert_eq!(report.source.unit, "nanoseconds");
    assert!(!report.truncated);

    assert_eq!(report.direct_callers[0].name, "caller_a");
    assert_eq!(report.direct_callers[0].samples, 60);
    assert!((report.direct_callers[0].percent - 60.0).abs() < f64::EPSILON);
    assert!(
        report
            .direct_callers
            .iter()
            .any(|c| c.name == "caller_b" && c.samples == 20)
    );
    assert!(
        report
            .direct_callers
            .iter()
            .any(|c| c.name == "[root]" && c.samples == 10)
    );
    assert!(
        report
            .call_paths
            .iter()
            .any(|p| p.path == "root;caller_a;target" && p.samples == 60)
    );
    assert!(
        report
            .call_paths
            .iter()
            .any(|p| p.path == "root;caller_a;target;caller_a;target" && p.samples == 10)
    );

    // Self/leaf mode: only stacks where `target` is the leaf (50 + 10 = 60 / 100 ns).
    let self_report = analyze_callers_folded(
        folded,
        source.clone(),
        AnalysisCapabilities::standalone_folded(),
        "target",
        true,
        10,
        0.0,
    )
    .unwrap();
    assert_eq!(self_report.total_samples, 100);
    assert_eq!(self_report.matched_samples, 60);
    assert_eq!(self_report.direct_callers.len(), 1);
    assert_eq!(self_report.direct_callers[0].name, "caller_a");
    assert_eq!(self_report.direct_callers[0].samples, 60);

    // Limit bounds JSON output and flags truncation.
    let bounded = analyze_callers_folded(
        folded,
        source,
        AnalysisCapabilities::standalone_folded(),
        "target",
        false,
        1,
        0.0,
    )
    .unwrap();
    assert_eq!(bounded.direct_callers.len(), 1);
    assert_eq!(bounded.call_paths.len(), 1);
    assert!(bounded.truncated);
    assert_eq!(bounded.total_direct_callers, 3);
}

#[test]
fn analyze_callers_escapes_terminal_output_and_handles_empty_matches() {
    let hostile = "app;bad\x1b[31m\u{202e}caller;bad\x1b[32mtarget 40\napp;other 60\n";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hostile.folded");
    std::fs::write(&file, hostile).unwrap();

    let text_cli = hotlap::run_cli([
        "hotlap",
        "analyze",
        file.to_str().unwrap(),
        "callers",
        "target",
    ])
    .unwrap();
    assert!(!text_cli.stdout.contains('\x1b'), "{:?}", text_cli.stdout);
    assert!(
        !text_cli.stdout.contains('\u{202e}'),
        "{:?}",
        text_cli.stdout
    );
    assert!(text_cli.stdout.contains("40 / 100"));

    let json_cli = hotlap::run_cli([
        "hotlap",
        "analyze",
        file.to_str().unwrap(),
        "callers",
        "target",
        "--json",
        "--limit",
        "5",
    ])
    .unwrap();
    let parsed: Value = serde_json::from_str(&json_cli.stdout).unwrap();
    assert_eq!(parsed["total_samples"], 100);
    assert_eq!(parsed["matched_samples"], 40);
    assert_eq!(
        parsed["direct_callers"][0]["name"],
        "bad\x1b[31m\u{202e}caller"
    );

    let empty = analyze_callers_input(&file, None, "nonexistent_fn", false, 10, 0.0).unwrap();
    assert_eq!(empty.total_samples, 100);
    assert_eq!(empty.matched_samples, 0);
    let empty_text = render_callers_report(&empty, false).unwrap();
    assert!(empty_text.contains("No symbols match 'nonexistent_fn'"));
}

#[test]
fn analyze_callers_works_on_legacy_and_multi_lane_svgs() {
    let dir = tempfile::tempdir().unwrap();
    let svg_path = dir.path().join("multi.svg");
    BuiltinFlamegraphRenderer
        .render_lanes(&MultiLaneFlamegraphRequest {
            title: "Async".to_owned(),
            subtitle: None,
            lanes: vec![
                FlamegraphLane {
                    id: "tasks_busy".to_owned(),
                    title: "Busy".to_owned(),
                    scope: "tasks_busy".to_owned(),
                    unit: "nanoseconds".to_owned(),
                    count_name: "ns".to_owned(),
                    folded_stacks: "runtime;handler_a;db_query 70\nruntime;handler_b;db_query 30\n"
                        .to_owned(),
                },
                FlamegraphLane {
                    id: "tasks_scheduled".to_owned(),
                    title: "Scheduled".to_owned(),
                    scope: "tasks_scheduled".to_owned(),
                    unit: "nanoseconds".to_owned(),
                    count_name: "ns".to_owned(),
                    folded_stacks: "runtime;queue_wait 200\n".to_owned(),
                },
            ],
            output: svg_path.clone(),
        })
        .unwrap();

    let out = hotlap::run_cli([
        "hotlap",
        "analyze",
        svg_path.to_str().unwrap(),
        "--lane",
        "tasks_busy",
        "callers",
        "db_query",
        "--json",
    ])
    .unwrap();
    let json: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(json["source"]["kind"], "legacy_svg");
    assert_eq!(json["source"]["lane"], "tasks_busy");
    assert_eq!(json["source"]["unit"], "nanoseconds");
    assert_eq!(json["total_samples"], 100);
    assert_eq!(json["matched_samples"], 100);
    assert_eq!(json["direct_callers"][0]["name"], "handler_a");
    assert_eq!(json["direct_callers"][0]["samples"], 70);
    assert_eq!(json["direct_callers"][1]["name"], "handler_b");
    assert_eq!(json["direct_callers"][1]["samples"], 30);
    assert_eq!(json["call_paths"][0]["path"], "runtime;handler_a;db_query");
}

#[test]
fn analyze_callers_works_offline_on_relocated_beam_lanes_and_enforces_provenance_gates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let folded = "\
gen_server:loop/7;Elixir.MyApp.Orders:handle_call/3;Elixir.MyApp.Repo:query/2 60
gen_server:loop/7;Elixir.MyApp.Billing:charge/2;Elixir.MyApp.Repo:query/2 30
gen_server:loop/7;lists:reverse/1 10
";
    let record = beam_capture(
        "beam_samples",
        MeasurementQuantity::SampleCount,
        MeasurementUnit::Samples,
        100,
        beam_meta("inc-1"),
    );
    write_beam_capture_dir(
        root,
        "beam_samples",
        "stacks.beam.samples.folded",
        folded,
        &record,
        Some("BEAM sidecar joined to native PID 4242.\n"),
    );
    std::fs::write(root.join("stacks.folded"), "native_main;native_work 50\n").unwrap();

    // Works offline on relocated capture root with Elixir display syntax query.
    let out = hotlap::run_cli([
        "hotlap",
        "analyze",
        root.to_str().unwrap(),
        "--lane",
        "beam_samples",
        "callers",
        "MyApp.Repo.query/2",
        "--json",
    ])
    .unwrap();
    let json: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(json["source"]["scope"], "beam");
    assert_eq!(json["source"]["unit"], "samples");
    assert_eq!(json["total_samples"], 100);
    assert_eq!(json["matched_samples"], 90);
    assert_eq!(
        json["direct_callers"][0]["name"],
        "Elixir.MyApp.Orders:handle_call/3"
    );
    assert_eq!(json["direct_callers"][0]["samples"], 60);
    assert_eq!(
        json["direct_callers"][1]["name"],
        "Elixir.MyApp.Billing:charge/2"
    );

    // Direct `beam/` subdirectory also works offline.
    let direct = analyze_callers_input(
        &root.join("beam"),
        Some("beam_samples"),
        "Elixir.MyApp.Repo:query/2",
        false,
        10,
        0.0,
    )
    .unwrap();
    assert_eq!(direct.total_samples, 100);
    assert_eq!(direct.matched_samples, 90);

    // Refuse invalid join-status.txt.
    std::fs::write(
        root.join("beam/join-status.txt"),
        "BEAM sidecar joined to native PID 9999.\n",
    )
    .unwrap();
    assert!(analyze_callers_input(root, Some("beam_samples"), "Repo", false, 10, 0.0).is_err());

    // Restore valid join-status, then refuse relabeled_jit.
    std::fs::write(
        root.join("beam/join-status.txt"),
        "BEAM sidecar joined to native PID 4242.\n",
    )
    .unwrap();
    let mut relabeled = record.clone();
    relabeled.series[0].beam.as_mut().unwrap().relabeled_jit = true;
    std::fs::write(
        root.join("beam/capture.json"),
        relabeled.to_json_pretty().unwrap(),
    )
    .unwrap();
    assert!(analyze_callers_input(root, Some("beam_samples"), "Repo", false, 10, 0.0).is_err());

    // Refuse unavailable coverage status.
    let mut unavailable = record;
    unavailable.series[0].coverage.status = CoverageStatus::Unavailable;
    unavailable.series[0].coverage.observed_records = None;
    unavailable.series[0].coverage.dropped_records = None;
    unavailable.series[0].coverage.unresolved_frames = None;
    unavailable.series[0].coverage.total_value = None;
    std::fs::write(
        root.join("beam/capture.json"),
        unavailable.to_json_pretty().unwrap(),
    )
    .unwrap();
    assert!(analyze_callers_input(root, Some("beam_samples"), "Repo", false, 10, 0.0).is_err());
}

type DiffMutationCase = (&'static str, fn(&mut CaptureRecord));

fn beam_diff_incompatibility_cases() -> [DiffMutationCase; 10] {
    [
        ("method_kind", |rec| {
            rec.series[0].method = CollectionMethod::Exact {
                mechanism: "process_info".to_owned(),
            };
        }),
        ("method_frequency", |rec| {
            rec.series[0].method = CollectionMethod::Sampled {
                mechanism: "beam_sidecar".to_owned(),
                frequency_hz: Some(500),
                interval_ns: None,
            };
        }),
        ("source_event", |rec| {
            rec.series[0].source.event = Some("different_event".to_owned());
        }),
        ("cohort_stratum", |rec| {
            rec.series[0].beam.as_mut().unwrap().stratum = BeamStratum::TopN;
        }),
        ("cohort_scheduler_class", |rec| {
            rec.series[0].beam.as_mut().unwrap().scheduler_class =
                Some(BeamSchedulerClass::DirtyCpu);
        }),
        ("cohort_jit_mode", |rec| {
            rec.series[0].beam.as_mut().unwrap().node.jit_mode = Some("interp".to_owned());
        }),
        ("cohort_code_epoch", |rec| {
            rec.series[0].beam.as_mut().unwrap().code_epoch = Some(BeamCodeEpoch {
                module: "orders".to_owned(),
                version: Some("2".to_owned()),
                md5_hex: Some("fedcba9876543210".to_owned()),
            });
        }),
        ("clock_non_monotonic", |rec| {
            rec.series[0].clock = ClockDomain::WallUnixMs;
        }),
        ("clock_missing_window", |rec| {
            rec.series[0].window.end_ns = None;
        }),
        ("loss_dropped_records", |rec| {
            rec.series[0].coverage.dropped_records = Some(1);
            rec.series[0].coverage.status = CoverageStatus::Partial;
        }),
    ]
}

#[test]
fn offline_beam_diff_refuses_mismatched_scope_event_method_cohort_clock_or_loss() {
    let base_dir = tempfile::tempdir().unwrap();
    let base_rec = beam_capture(
        "beam_samples",
        MeasurementQuantity::SampleCount,
        MeasurementUnit::Samples,
        100,
        beam_meta("inc-before"),
    );
    write_beam_capture_dir(
        base_dir.path(),
        "beam_samples",
        "stacks.beam.samples.folded",
        "gen_server:loop/7;orders:run/1 100\n",
        &base_rec,
        Some("BEAM sidecar joined to native PID 4242.\n"),
    );
    let before = analyze_input(&base_dir.path().join("beam"), Some("beam_samples")).unwrap();

    // Compatible run with a different exec_incarnation succeeds.
    let ok_dir = tempfile::tempdir().unwrap();
    let ok_rec = beam_capture(
        "beam_samples",
        MeasurementQuantity::SampleCount,
        MeasurementUnit::Samples,
        100,
        beam_meta("inc-after"),
    );
    write_beam_capture_dir(
        ok_dir.path(),
        "beam_samples",
        "stacks.beam.samples.folded",
        "gen_server:loop/7;orders:run/1 100\n",
        &ok_rec,
        Some("BEAM sidecar joined to native PID 4242.\n"),
    );
    let ok_after = analyze_input(&ok_dir.path().join("beam"), Some("beam_samples")).unwrap();
    assert!(validate_diff_compatibility(&before.source, &ok_after.source).is_ok());

    for (label, mutate) in beam_diff_incompatibility_cases() {
        let mut bad_rec = ok_rec.clone();
        mutate(&mut bad_rec);
        let bad_dir = tempfile::tempdir().unwrap();
        write_beam_capture_dir(
            bad_dir.path(),
            "beam_samples",
            "stacks.beam.samples.folded",
            "gen_server:loop/7;orders:run/1 100\n",
            &bad_rec,
            Some("BEAM sidecar joined to native PID 4242.\n"),
        );
        let after = analyze_input(&bad_dir.path().join("beam"), Some("beam_samples")).unwrap();
        assert!(
            validate_diff_compatibility(&before.source, &after.source).is_err(),
            "expected diff rejection for {label}"
        );
    }

    let native_dir = tempfile::tempdir().unwrap();
    std::fs::write(native_dir.path().join("stacks.folded"), "main;work 100\n").unwrap();
    let native = analyze_input(native_dir.path(), None).unwrap();
    assert!(validate_diff_compatibility(&before.source, &native.source).is_err());
}

#[derive(Default)]
struct ClarityRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl CommandRunner for ClarityRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands.lock().unwrap().push(command.clone());
        if command.args == ["--version"] {
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: format!("{} 1.0\n", command.program).into_bytes(),
                stderr: Vec::new(),
            });
        }
        match command.program.as_str() {
            "strace" => {
                let out = command.args.windows(2).find(|w| w[0] == "-o").unwrap()[1].clone();
                std::fs::write(
                    out,
                    "123 12:00:00.000000 read(3, \"x\", 1) = 1 <0.001000>\n",
                )?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            "perf" if command.args.get(1).map(String::as_str) == Some("record") => {
                for (k, v) in &command.env {
                    if k == "HOTLAP_OFFCPU_TARGET_PID" {
                        std::fs::write(v, "42\n")?;
                    }
                }
                let out = command.args.windows(2).find(|w| w[0] == "-o").unwrap()[1].clone();
                std::fs::write(out, b"PERFILE2")?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            "perf" => Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"100.000000 [0000] beam.smp[42] 5.000 1.000 2.000\n".to_vec(),
                stderr: Vec::new(),
            }),
            "xctrace" if command.args.first().map(String::as_str) == Some("record") => {
                let out = command
                    .args
                    .windows(2)
                    .find(|w| w[0] == "--output")
                    .unwrap()[1]
                    .clone();
                std::fs::create_dir_all(out)?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            "xctrace" if command.args.contains(&"--toc".to_owned()) => Ok(CommandOutput {
                status_code: Some(0),
                stdout: br#"<trace-toc><run><info><target><process type="launched" pid="42" return-exit-status="0"/></target></info></run></trace-toc>"#.to_vec(),
                stderr: Vec::new(),
            }),
            "xctrace" => {
                let out = command
                    .args
                    .windows(2)
                    .find(|w| w[0] == "--output")
                    .unwrap()[1]
                    .clone();
                let xpath = command
                    .args
                    .windows(2)
                    .find(|w| w[0] == "--xpath")
                    .unwrap()[1]
                    .as_str();
                let body = if xpath.contains("syscall") {
                    r#"<table><row><process pid="42"/><syscall fmt="read">BSC_read</syscall><duration>500000</duration></row></table>"#
                } else if xpath.contains("context-switch-sample") {
                    r#"<table><row><event-time>100</event-time><thread id="t"><tid>11</tid><process id="p"><pid>42</pid></process></thread><process ref="p"/><thread-state>Blocked</thread-state><tagged-backtrace><frame name="__ulock_wait"/><frame name="main"/></tagged-backtrace></row></table>"#
                } else {
                    r#"<table><row><start-time>100</start-time><thread id="t"><tid>11</tid><process id="p"><pid>42</pid></process></thread><thread-state>Blocked</thread-state><duration>250</duration><process ref="p"/></row><row><start-time>350</start-time><thread ref="t"/><thread-state>Idle</thread-state><duration>9000</duration><process ref="p"/></row></table>"#
                };
                std::fs::write(out, body)?;
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            other => panic!("unexpected command {other}"),
        }
    }
}

fn beam_request(
    kind: ProfileKind,
    out_dir: std::path::PathBuf,
    symbols: bool,
    offcpu_method: Option<OffcpuMethod>,
) -> ProfileRequest {
    ProfileRequest {
        kind,
        command: vec!["erl".to_owned(), "-noshell".to_owned()],
        out_dir,
        name: None,
        json: false,
        symbols,
        symbolizer: SymbolizerKind::RustAddr2line,
        frequency: 997,
        event: PerfEvent::Default,
        call_graph: PerfCallGraph::Dwarf,
        pid: None,
        tids: Vec::new(),
        threads_of_pid: None,
        duration_secs: 3600,
        offcpu_method,
        async_backend: None,
        tokio_console_addr: None,
    }
}

#[test]
fn strace_and_offcpu_emit_collector_clarity_without_weakening_redaction() {
    let strace_spec = build_strace_command(Path::new("out.strace"), vec!["erl".to_owned()]);
    assert!(
        strace_spec
            .args
            .windows(2)
            .any(|w| w == ["-e", "raw=execve,execveat"])
    );

    let runner = ClarityRunner::default();
    let tmp = tempfile::tempdir().unwrap();

    let strace_res = StraceBackend::new(&runner)
        .profile(&beam_request(
            ProfileKind::Latency,
            tmp.path().join("strace"),
            false,
            None,
        ))
        .unwrap();
    let strace_summary: Value =
        serde_json::from_str(&std::fs::read_to_string(strace_res.layout.summary_json()).unwrap())
            .unwrap();
    assert_eq!(
        strace_summary["collector_clarity"]["data_basis"],
        "syscall_durations"
    );
    assert_eq!(
        strace_summary["collector_clarity"]["beam_lane_status"],
        "unavailable"
    );
    assert!(
        strace_res
            .manifest
            .diagnostics
            .iter()
            .any(|d| d.contains("collector clarity:") && d.contains("syscall_durations"))
    );

    let offcpu_res = OffcpuBackend::new(&runner)
        .profile(&beam_request(
            ProfileKind::Offcpu,
            tmp.path().join("offcpu"),
            true,
            Some(OffcpuMethod::PerfSched),
        ))
        .unwrap();
    let offcpu_summary: Value =
        serde_json::from_str(&std::fs::read_to_string(offcpu_res.layout.summary_json()).unwrap())
            .unwrap();
    assert_eq!(
        offcpu_summary["collector_clarity"]["data_basis"],
        "os_thread_waits_and_sched_delay"
    );
    assert!(
        offcpu_res
            .manifest
            .diagnostics
            .iter()
            .any(|d| d.contains("collector clarity:") && d.contains("beam_wake_to_run=unmeasured"))
    );
}

#[test]
fn xctrace_and_sampled_scheduler_emit_collector_clarity_and_idle_distinction() {
    let runner = ClarityRunner::default();
    let tmp = tempfile::tempdir().unwrap();
    let xc_out = tmp.path().join("xctrace-offcpu");
    let xc_res = MacosXctraceBackend::new(&runner)
        .profile(&beam_request(
            ProfileKind::Offcpu,
            xc_out.clone(),
            true,
            None,
        ))
        .unwrap();
    let xc_summary: Value =
        serde_json::from_str(&std::fs::read_to_string(xc_res.layout.summary_json()).unwrap())
            .unwrap();
    assert_eq!(xc_summary["total_blocked_ns"], 250);
    assert_eq!(xc_summary["boundaries"]["excluded_idle"]["ns"], 9000);
    assert_eq!(
        xc_summary["collector_clarity"]["idle_excluded_from_blocked"],
        true
    );
    assert_eq!(
        xc_summary["collector_clarity"]["data_basis"],
        "os_thread_waits"
    );
    assert!(
        xc_res
            .manifest
            .diagnostics
            .iter()
            .any(|d| d.contains("Idle excluded") && d.contains("beam_lane=unavailable"))
    );

    let analyzed = analyze_input(&xc_out, None).unwrap();
    assert!(
        analyzed
            .warnings
            .iter()
            .any(|w| w.contains("collector clarity:") && w.contains("beam_wake_to_run=unmeasured")),
        "{:?}",
        analyzed.warnings
    );

    let sampled = CollectorAvailabilitySummary::sampled_beam_scheduler("beam_sidecar");
    assert_eq!(
        sampled.data_basis,
        CollectorDataBasis::SampledSchedulerState
    );
    assert!(sampled.wake_to_run_claim.contains("matched wakeup->run"));
}

#[test]
fn scheduling_states_and_wake_to_run_delay_enforce_matched_events() {
    assert!(!SchedulingObservationKind::Idle.supports_wake_to_run_latency());
    assert!(!SchedulingObservationKind::BlockedOsThread.supports_wake_to_run_latency());
    assert!(!SchedulingObservationKind::QueuedBeamProcess.supports_wake_to_run_latency());
    assert!(SchedulingObservationKind::MeasuredWakeToRunDelay.supports_wake_to_run_latency());

    // Overlapping double wakeup without intervening run is ambiguous and never paired.
    let ambiguous = vec![
        WakeRunEvent {
            node: "n1@host".into(),
            vm_incarnation: "inc-1".into(),
            clock_domain: "beam-mono".into(),
            pid: "<0.42.0>".into(),
            monotonic_ns: 100,
            kind: WakeRunEventKind::Wakeup,
        },
        WakeRunEvent {
            node: "n1@host".into(),
            vm_incarnation: "inc-1".into(),
            clock_domain: "beam-mono".into(),
            pid: "<0.42.0>".into(),
            monotonic_ns: 120,
            kind: WakeRunEventKind::Wakeup,
        },
        WakeRunEvent {
            node: "n1@host".into(),
            vm_incarnation: "inc-1".into(),
            clock_domain: "beam-mono".into(),
            pid: "<0.42.0>".into(),
            monotonic_ns: 150,
            kind: WakeRunEventKind::Run,
        },
    ];
    let amb = measure_wake_to_run_delays(&ambiguous).unwrap();
    assert_eq!(amb.matched_pairs, 0);
    assert_eq!(amb.ambiguous_events, 3);
    assert_eq!(amb.p50_ns, None);
    assert_eq!(amb.p99_ns, None);

    // Wall clock domain is rejected.
    let wall = vec![WakeRunEvent {
        node: "n1@host".into(),
        vm_incarnation: "inc-1".into(),
        clock_domain: "wall_unix_ms".into(),
        pid: "<0.42.0>".into(),
        monotonic_ns: 100,
        kind: WakeRunEventKind::Wakeup,
    }];
    assert!(matches!(
        measure_wake_to_run_delays(&wall),
        Err(WakeToRunError::IncompatibleClockDomain { .. })
    ));
}

#[test]
fn real_otp29_tprof_and_lcnt_fixtures_parse_via_api_and_cli() {
    let ct = parse_tprof_reader(
        OTP29_TPROF_CALL_TIME.as_bytes(),
        TprofMode::CallTime,
        &["Elixir.MyApp."],
    )
    .unwrap();
    assert!(ct.lab_scope);
    assert_eq!(ct.unit, "microseconds");
    assert_eq!(ct.skipped_lines, 0);
    assert_eq!(ct.entries.len(), 5);
    assert_eq!(ct.entries[0].symbol.display, "my mod:my fun/1");
    assert_eq!(ct.entries[0].calls, 10);
    assert_eq!(ct.entries[0].measurement, 500);
    assert_eq!(ct.entries[0].process.as_deref(), Some("<0.83.0>"));

    let cc = parse_tprof_reader(
        OTP29_TPROF_CALL_COUNT.as_bytes(),
        TprofMode::CallCount,
        &["Elixir.MyApp."],
    )
    .unwrap();
    assert!(cc.lab_scope);
    assert_eq!(cc.unit, "count");
    assert_eq!(cc.skipped_lines, 0);
    assert_eq!(cc.entries.len(), 5);
    assert_eq!(cc.entries[0].symbol.display, "lists:sum/2");
    assert_eq!(cc.entries[0].calls, 5001);
    assert_eq!(cc.entries[0].measurement, 5001);

    let cm = parse_tprof_reader(
        OTP29_TPROF_CALL_MEMORY.as_bytes(),
        TprofMode::CallMemory,
        &["Elixir.MyApp."],
    )
    .unwrap();
    assert!(cm.lab_scope);
    assert_eq!(cm.unit, "words");
    assert_eq!(cm.skipped_lines, 0);
    assert_eq!(cm.entries.len(), 3);
    assert_eq!(cm.entries[0].symbol.display, "lists:seq_loop/3");
    assert_eq!(cm.entries[0].measurement, 10_000);

    let lcnt_def = parse_lcnt_reader(OTP29_LCNT_DEFAULT.as_bytes()).unwrap();
    assert!(lcnt_def.lab_scope);
    assert_eq!(lcnt_def.unit, "microseconds");
    assert_eq!(lcnt_def.skipped_lines, 0);
    assert_eq!(lcnt_def.locks.len(), 2);
    assert_eq!(lcnt_def.locks[0].lock, "proc_main");
    assert_eq!(lcnt_def.locks[0].wait_time_us, 4500);

    let lcnt_hist = parse_lcnt_reader(OTP29_LCNT_WITH_TYPE_AND_HIST.as_bytes()).unwrap();
    assert_eq!(lcnt_hist.locks.len(), 2);
    assert_eq!(lcnt_hist.skipped_lines, 0);
    assert_eq!(lcnt_hist.locks[1].lock, "ets_tab");
    assert_eq!(lcnt_hist.locks[1].wait_time_us, 900);

    let tmp = tempfile::tempdir().unwrap();
    let tprof_file = tmp.path().join("tprof_mem.txt");
    let lcnt_file = tmp.path().join("lcnt.txt");
    std::fs::write(&tprof_file, OTP29_TPROF_CALL_MEMORY).unwrap();
    std::fs::write(&lcnt_file, OTP29_LCNT_WITH_TYPE_AND_HIST).unwrap();

    let tprof_cli = hotlap::run_cli([
        "hotlap",
        "plumbing",
        "parse",
        "beam",
        "tprof",
        "--lab-only",
        "--mode",
        "call-memory",
        "--app-prefix",
        "Elixir.MyApp.",
        "--json",
        tprof_file.to_str().unwrap(),
    ])
    .unwrap();
    let tprof_json: Value = serde_json::from_str(&tprof_cli.stdout).unwrap();
    assert_eq!(tprof_json["lab_scope"], true);
    assert_eq!(tprof_json["unit"], "words");
    assert_eq!(tprof_json["entries"][0]["measurement"], 10_000);

    let lcnt_cli = hotlap::run_cli([
        "hotlap",
        "plumbing",
        "parse",
        "beam",
        "lcnt",
        "--lab-only",
        "--json",
        lcnt_file.to_str().unwrap(),
    ])
    .unwrap();
    let lcnt_json: Value = serde_json::from_str(&lcnt_cli.stdout).unwrap();
    assert_eq!(lcnt_json["lab_scope"], true);
    assert_eq!(lcnt_json["unit"], "microseconds");
    assert_eq!(lcnt_json["locks"][0]["lock"], "proc_main");
}

#[test]
fn strict_span_correlation_and_callers_cli_parsing() {
    assert!(matches!(
        RequestSpan::try_new(
            "missing-end".into(),
            "a@host".into(),
            "inc-1".into(),
            "beam-mono".into(),
            "<0.9.0>".into(),
            Some(100),
            None,
        ),
        Err(CorrelationError::MissingEndpoint { .. })
    ));

    let span_a = RequestSpan::try_new(
        "req-a".into(),
        "a@host".into(),
        "inc-1".into(),
        "beam-mono".into(),
        "<0.9.0>".into(),
        Some(100),
        Some(200),
    )
    .unwrap();
    let span_other_node = RequestSpan::try_new(
        "req-b".into(),
        "b@host".into(),
        "inc-1".into(),
        "beam-mono".into(),
        "<0.9.0>".into(),
        Some(100),
        Some(200),
    )
    .unwrap();
    let obs = vec![ProcessObservation {
        node: "b@host".into(),
        vm_incarnation: "inc-1".into(),
        clock_domain: "beam-mono".into(),
        pid: "<0.9.0>".into(),
        monotonic_ns: 150,
        mailbox_depth: 77,
    }];
    let corr = correlate_request_spans(&[span_a.clone(), span_other_node], &obs).unwrap();
    assert_eq!(corr[0].span_id, "req-a");
    assert_eq!(corr[0].overlapping_observations, 0);
    assert_eq!(corr[0].peak_mailbox_depth, None);
    assert_eq!(corr[1].span_id, "req-b");
    assert_eq!(corr[1].overlapping_observations, 1);
    assert_eq!(corr[1].peak_mailbox_depth, Some(77));

    let overlap = RequestSpan::try_new(
        "req-overlap".into(),
        "a@host".into(),
        "inc-1".into(),
        "beam-mono".into(),
        "<0.9.0>".into(),
        Some(150),
        Some(250),
    )
    .unwrap();
    assert!(matches!(
        correlate_request_spans(&[span_a, overlap], &obs),
        Err(CorrelationError::OverlappingSpans { .. })
    ));

    let parsed = Cli::parse_from([
        "hotlap",
        "analyze",
        "run-dir",
        "callers",
        "handle_call",
        "--self",
        "--limit",
        "5",
        "--min-percent",
        "1",
        "--lane",
        "beam_samples",
        "--json",
    ]);
    assert!(parsed.command.requests_json());
}

#[test]
fn callers_handles_deep_recursion_without_quadratic_string_retention() {
    let dir = tempfile::tempdir().unwrap();
    let folded_path = dir.path().join("stacks.folded");
    let mut stack = String::with_capacity(20_000 * 7 + 8);
    for i in 0..20_000 {
        if i > 0 {
            stack.push(';');
        }
        stack.push_str("target");
    }
    stack.push_str(" 10\n");
    std::fs::write(&folded_path, &stack).unwrap();

    let analysis = analyze_callers_input(&folded_path, None, "target", false, 5, 0.0).unwrap();
    assert_eq!(analysis.total_samples, 10);
    assert_eq!(analysis.matched_samples, 10);
    assert_eq!(analysis.total_call_paths, 20_000);
    assert_eq!(analysis.call_paths.len(), 5);
    assert!(analysis.truncated);
    assert_eq!(analysis.call_paths[0].path, "target");
    assert_eq!(analysis.call_paths[1].path, "target;target");
}

#[test]
fn wake_to_run_preserves_equal_timestamp_input_order() {
    let ev = |ts: i64, kind: WakeRunEventKind| WakeRunEvent {
        node: "n@host".into(),
        vm_incarnation: "inc-1".into(),
        clock_domain: "beam-mono".into(),
        pid: "<0.42.0>".into(),
        monotonic_ns: ts,
        kind,
    };
    let stats = measure_wake_to_run_delays(&[
        ev(90, WakeRunEventKind::Wakeup),
        ev(100, WakeRunEventKind::Run),
        ev(100, WakeRunEventKind::Wakeup),
        ev(110, WakeRunEventKind::Run),
    ])
    .unwrap();
    assert_eq!(stats.matched_pairs, 2);
    assert_eq!(stats.unmatched_wakeups, 0);
    assert_eq!(stats.unmatched_runs, 0);
    assert_eq!(stats.ambiguous_events, 0);
    assert_eq!(stats.min_ns, Some(10));
    assert_eq!(stats.max_ns, Some(10));
}
