use hotlap::beam::capture::{
    BEAM_SIDECAR_SCHEMA_VERSION, BeamAggregationRejection, BeamCodeEpoch, BeamMetricKind,
    BeamNodeIdentity, BeamSchedulerClass, BeamSeriesMeta, BeamStratum, SidecarLimits,
    SidecarReadError, check_beam_pair_compatible, checked_counter_delta, read_sidecar_reader,
};
use hotlap::beam::detect::{
    BeamDetectError, BeamLaunchHint, ProcessSnapshot, classify_launch_hint, detect_beam_vms,
    redact_argv,
};
use hotlap::beam::symbols::{
    BeamSymbolOrigin, escape_folded_frame, escape_html, escape_terminal, parse_beam_symbol,
    search_matches,
};
use hotlap::capture::{
    CAPTURE_SCHEMA_VERSION, CaptureRecord, ClockDomain, CollectionMethod, CoverageInfo,
    CoverageStatus, ExecutionUnit, MeasurementQuantity, MeasurementSeries, MeasurementUnit,
    ProcessLifetime, StackCaptureMode, StackInfo, SumRejection, SymbolizationState, TimeWindow,
    Uncertainty,
};

fn beam_meta(kind: BeamMetricKind, incarnation: &str, os_start_ns: u64) -> BeamSeriesMeta {
    BeamSeriesMeta {
        schema_version: BEAM_SIDECAR_SCHEMA_VERSION,
        runtime_source: "hotlap_beam".to_owned(),
        metric_kind: kind,
        node: BeamNodeIdentity {
            node_name: Some("beam_control@localhost".to_owned()),
            exec_incarnation: incarnation.to_owned(),
            os_pid: Some(4242),
            os_start_ns: Some(os_start_ns),
            otp_release: Some("29".to_owned()),
            erts_version: Some("17.1.3".to_owned()),
            jit_mode: Some("jit:ns".to_owned()),
        },
        scheduler_class: Some(BeamSchedulerClass::Normal),
        stratum: BeamStratum::AllProcesses,
        code_epoch: Some(BeamCodeEpoch {
            module: "bench".to_owned(),
            version: Some("1".to_owned()),
            md5_hex: None,
        }),
        shared_owner_group: None,
        relabeled_jit: false,
        unknown_fields: Vec::new(),
    }
}

fn beam_series(
    id: &str,
    quantity: MeasurementQuantity,
    unit: MeasurementUnit,
    source: (&str, &str),
    window: (u64, u64),
    total: u64,
    beam: Option<BeamSeriesMeta>,
) -> MeasurementSeries {
    let (runtime, collector) = source;
    MeasurementSeries {
        id: id.to_owned(),
        quantity,
        unit,
        method: CollectionMethod::Exact {
            mechanism: "process_info".to_owned(),
        },
        source: hotlap::capture::CollectorSource {
            collector: collector.to_owned(),
            backend: None,
            runtime: Some(runtime.to_owned()),
            scope: Some("process".to_owned()),
            event: None,
            tool_version: None,
        },
        window: TimeWindow {
            start_ns: Some(window.0),
            end_ns: Some(window.1),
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
        execution_unit: ExecutionUnit::BeamProcess {
            pid: "<0.10.0>".to_owned(),
            node: Some("beam_control@localhost".to_owned()),
            registered_name: Some("worker".to_owned()),
        },
        stack: StackInfo {
            mode: StackCaptureMode::RuntimeFrames,
            symbolized: SymbolizationState::Complete,
            notes: Vec::new(),
        },
        uncertainty: Uncertainty::Exact,
        coverage: CoverageInfo {
            status: CoverageStatus::Complete,
            observed_records: Some(1),
            dropped_records: Some(0),
            unresolved_frames: Some(0),
            total_value: Some(total),
            notes: Vec::new(),
        },
        raw_refs: Vec::new(),
        observations: Vec::new(),
        beam,
    }
}

#[test]
fn capture_record_round_trips_mixed_beam_and_rejects_bad_sums() {
    let reductions = beam_series(
        "vm_reductions",
        MeasurementQuantity::Reductions,
        MeasurementUnit::Reductions,
        ("beam", "hotlap_beam"),
        (1000, 2000),
        12_000,
        Some(beam_meta(BeamMetricKind::Counter, "inc-1", 100)),
    );
    let vm_time = beam_series(
        "vm_cpu",
        MeasurementQuantity::CpuTime,
        MeasurementUnit::Nanoseconds,
        ("beam", "hotlap_beam"),
        (2000, 3000),
        500_000,
        Some(beam_meta(BeamMetricKind::Counter, "inc-1", 100)),
    );
    let host_time = beam_series(
        "host_cpu",
        MeasurementQuantity::CpuTime,
        MeasurementUnit::Nanoseconds,
        ("native", "perf"),
        (3000, 4000),
        500_000,
        None,
    );
    let gauge_a = beam_series(
        "mb_a",
        MeasurementQuantity::MailboxDepth,
        MeasurementUnit::Count,
        ("beam", "hotlap_beam"),
        (1000, 1000),
        10,
        Some(beam_meta(BeamMetricKind::Gauge, "inc-1", 100)),
    );
    let gauge_b = beam_series(
        "mb_b",
        MeasurementQuantity::MailboxDepth,
        MeasurementUnit::Count,
        ("beam", "hotlap_beam"),
        (2000, 2000),
        15,
        Some(beam_meta(BeamMetricKind::Gauge, "inc-1", 100)),
    );
    let reused_meta = beam_meta(BeamMetricKind::Counter, "inc-1", 999);
    let mut reused_red = beam_series(
        "vm_reductions_reused",
        MeasurementQuantity::Reductions,
        MeasurementUnit::Reductions,
        ("beam", "hotlap_beam"),
        (2000, 3000),
        1_000,
        Some(reused_meta),
    );
    reused_red.process.start_ns = Some(999);

    let record = CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-beam-mixed".to_owned(),
        name: Some("mixed-beam".to_owned()),
        command: vec!["erl".to_owned()],
        cwd: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1_700_000_000_000,
        ended_at_unix_ms: Some(1_700_000_001_000),
        exit_status: Some(0),
        record_target: "command".to_owned(),
        series: vec![reductions, vm_time, host_time, gauge_a, gauge_b, reused_red],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    };

    let json = record.to_json_pretty().unwrap();
    let decoded = CaptureRecord::from_json_str(&json).unwrap();
    assert_eq!(decoded.to_json_pretty().unwrap(), json);
    assert!(matches!(
        decoded.try_sum_series(&["vm_reductions", "vm_cpu"]),
        Err(SumRejection::IncompatibleQuantity { .. })
    ));
    assert!(matches!(
        decoded.try_sum_series(&["vm_cpu", "host_cpu"]),
        Err(SumRejection::IncompatibleCollector { .. })
    ));
    assert!(matches!(
        decoded.try_sum_series(&["mb_a", "mb_b"]),
        Err(SumRejection::NonAdditiveQuantity { .. })
    ));
    assert!(matches!(
        decoded.try_sum_series(&["vm_reductions", "vm_reductions_reused"]),
        Err(SumRejection::IncompatibleRuntime { .. })
    ));

    let mut incomplete = decoded;
    incomplete.series.last_mut().unwrap().beam = None;
    assert!(matches!(
        incomplete.try_sum_series(&["vm_reductions", "vm_reductions_reused"]),
        Err(SumRejection::IncompatibleRuntime { .. })
    ));

    // Legacy JSON without `beam` field deserializes cleanly with beam=None.
    let stripped = json.replace("\"beam\":", "\"ignored_beam\":");
    assert!(serde_json::from_str::<serde_json::Value>(&stripped).is_ok());
}

#[test]
fn counter_delta_and_gauge_compatibility_guards() {
    let m = beam_meta(BeamMetricKind::Counter, "inc-1", 100);
    assert_eq!(checked_counter_delta(&m.node, &m.node, 50, 75), Ok(25));
    assert!(matches!(
        checked_counter_delta(&m.node, &m.node, 75, 50),
        Err(BeamAggregationRejection::NegativeCounterDelta { .. })
    ));
    let mut g = m;
    g.metric_kind = BeamMetricKind::Gauge;
    assert_eq!(
        check_beam_pair_compatible(&g, &g),
        Err(BeamAggregationRejection::NonAdditiveGauge)
    );
}

#[test]
fn sidecar_streaming_enforces_bounds_and_preserves_missing_data() {
    let data = concat!(
        r#"{"schema_version":1,"kind":"mailbox_sample","pid":"<0.9.0>","extra_opt":"v"}"#,
        "\n",
        r#"{"schema_version":1,"kind":"truncated"#
    );
    let parsed = read_sidecar_reader(data.as_bytes(), SidecarLimits::default()).unwrap();
    assert_eq!(parsed.records.len(), 1);
    assert!(parsed.truncated_tail_dropped);
    assert_eq!(parsed.records[0].value, None);
    assert_eq!(parsed.degraded_unknown_fields, vec!["extra_opt".to_owned()]);
    assert!(matches!(
        read_sidecar_reader(
            data.as_bytes(),
            SidecarLimits {
                max_total_bytes: 10,
                ..SidecarLimits::default()
            }
        ),
        Err(SidecarReadError::TooManyBytes { limit: 10 })
    ));
}

#[test]
fn detect_and_symbols_cover_core_beam_acceptance() {
    let argv: Vec<String> = [
        "_build/prod/rel/my_app/bin/my_app",
        "start",
        "-setcookie",
        "SECRET_COOKIE_XYZ",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();
    assert_eq!(
        classify_launch_hint(&argv),
        Some(BeamLaunchHint::ReleaseScript)
    );
    assert!(!redact_argv(&argv).join(" ").contains("SECRET_COOKIE_XYZ"));

    let snaps = vec![
        ProcessSnapshot {
            pid: 50,
            ppid: Some(1),
            start_ns: Some(10),
            executable: "/bin/sh".to_owned(),
            argv: argv.clone(),
        },
        ProcessSnapshot {
            pid: 51,
            ppid: Some(50),
            start_ns: Some(20),
            executable: "/nix/store/otp/erts-17.1.3/bin/beam.smp".to_owned(),
            argv: vec!["beam.smp".to_owned(), "--cookie=INNER_SECRET".to_owned()],
        },
    ];
    let det = detect_beam_vms(&argv, &snaps, "linux_perf", "linux_perf", None, &[]).unwrap();
    assert!(!det.confirmed);
    assert_eq!(det.control_provenance, "image_name_hint_only");
    assert_eq!(det.vms.len(), 1);
    assert_eq!(det.launcher_pids, vec![50]);
    assert!(!format!("{det:?}").contains("INNER_SECRET"));

    let mut dup = snaps;
    dup.push(ProcessSnapshot {
        pid: 51,
        ppid: Some(1),
        start_ns: Some(99),
        executable: "/bin/bash".to_owned(),
        argv: vec!["bash".to_owned()],
    });
    assert!(matches!(
        detect_beam_vms(&argv, &dup, "linux_perf", "linux_perf", None, &[]),
        Err(BeamDetectError::PidReuseConflict { pid: 51, .. })
    ));

    let sym = parse_beam_symbol(
        "Elixir.MyApp.Orders.Server:handle_call/3",
        &["Elixir.MyApp."],
    );
    assert_eq!(sym.display, "MyApp.Orders.Server.handle_call/3");
    assert_eq!(sym.origin, BeamSymbolOrigin::App);
    assert!(search_matches(
        &sym,
        "Elixir.MyApp.Orders.Server:handle_call/3"
    ));
    assert!(search_matches(&sym, "MyApp.Orders.Server.handle_call/3"));
    assert!(!escape_folded_frame("a;b\nc").contains(';'));
    assert!(!escape_html("<&>").contains('<'));
    assert!(!escape_terminal("\x1b[0m").contains('\x1b'));
}

#[test]
fn beam_replay_requires_valid_sibling_evidence_and_preserves_native_lanes() {
    let samples = beam_series(
        "beam_samples",
        MeasurementQuantity::SampleCount,
        MeasurementUnit::Samples,
        ("beam", "hotlap_beam"),
        (1000, 2000),
        3,
        Some(beam_meta(BeamMetricKind::Counter, "inc-1", 100)),
    );
    let record = CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-beam-mixed".to_owned(),
        name: Some("mixed-beam".to_owned()),
        command: vec!["erl".to_owned()],
        cwd: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1_700_000_000_000,
        ended_at_unix_ms: Some(1_700_000_001_000),
        exit_status: Some(0),
        record_target: "beam_sidecar".to_owned(),
        series: vec![samples],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let beam = root.join("beam");
    std::fs::create_dir(&beam).unwrap();
    std::fs::write(root.join("stacks.folded"), "native 2\n").unwrap();
    std::fs::write(beam.join("stacks.folded"), "wrong 9\n").unwrap();
    std::fs::write(beam.join("stacks.beam.samples.folded"), "app;worker 3\n").unwrap();
    let json = record.to_json_pretty().unwrap();
    std::fs::write(root.join("capture.json"), &json).unwrap();
    let analyze = |path: &std::path::Path, lane| hotlap::analysis::analyze_input(path, Some(lane));
    assert!(analyze(root, "beam_samples").is_err());
    std::fs::write(beam.join("capture.json"), &json).unwrap();
    for path in [root, beam.as_path()] {
        let report = analyze(path, "beam_samples").unwrap();
        assert_eq!(report.source.unit, "samples");
        assert_eq!(report.total_samples, 3);
    }
    assert_eq!(analyze(root, "os_threads").unwrap().total_samples, 2);
    let mut bad = record;
    bad.series[0].unit = MeasurementUnit::Nanoseconds;
    std::fs::write(beam.join("capture.json"), bad.to_json_pretty().unwrap()).unwrap();
    assert!(analyze(root, "beam_samples").is_err());
    bad.series[0].unit = MeasurementUnit::Samples;
    bad.series[0].beam = None;
    std::fs::write(beam.join("capture.json"), bad.to_json_pretty().unwrap()).unwrap();
    assert!(analyze(root, "beam_samples").is_err());
}

#[test]
fn beam_replay_requires_verified_join_status_and_matching_provenance_for_diffs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let beam = root.join("beam");
    std::fs::create_dir(&beam).unwrap();
    std::fs::write(beam.join("stacks.beam.samples.folded"), "app;worker 3\n").unwrap();
    let analyze = |path: &std::path::Path, lane| hotlap::analysis::analyze_input(path, Some(lane));

    let mut valid_record = CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-beam-mixed".to_owned(),
        name: Some("mixed-beam".to_owned()),
        command: vec!["erl".to_owned()],
        cwd: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1_700_000_000_000,
        ended_at_unix_ms: Some(1_700_000_001_000),
        exit_status: Some(0),
        record_target: "beam_sidecar".to_owned(),
        series: vec![beam_series(
            "beam_samples",
            MeasurementQuantity::SampleCount,
            MeasurementUnit::Samples,
            ("beam", "hotlap_beam"),
            (1000, 2000),
            3,
            Some(beam_meta(BeamMetricKind::Counter, "inc-1", 100)),
        )],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    };
    std::fs::write(
        beam.join("capture.json"),
        valid_record.to_json_pretty().unwrap(),
    )
    .unwrap();
    std::fs::write(
        beam.join("join-status.txt"),
        "BEAM sidecar evidence unavailable. PID mismatch\n",
    )
    .unwrap();
    assert!(analyze(root, "beam_samples").is_err());
    let padded_bad = format!(
        "BEAM sidecar joined to native PID {}4242junk",
        "0".repeat(230)
    );
    for bad_status in [
        "BEAM sidecar joined to native PID ",
        "BEAM sidecar joined to native PID abc.\n",
        "BEAM sidecar joined to native PID 9999.\n",
        padded_bad.as_str(),
    ] {
        std::fs::write(beam.join("join-status.txt"), bad_status).unwrap();
        assert!(
            analyze(root, "beam_samples").is_err(),
            "expected rejection for {bad_status:?}"
        );
        assert!(
            analyze(&beam, "beam_samples").is_err(),
            "expected direct beam/ rejection for {bad_status:?}"
        );
    }
    std::fs::write(
        beam.join("join-status.txt"),
        "BEAM sidecar joined to native PID 4242.\n",
    )
    .unwrap();
    assert_eq!(analyze(root, "beam_samples").unwrap().total_samples, 3);

    // Diffing BEAM runs must reject changed runtime_source or relabeled_jit.
    let other_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        other_dir.path().join("stacks.beam.samples.folded"),
        "app;worker 3\n",
    )
    .unwrap();
    valid_record.series[0].beam.as_mut().unwrap().code_epoch = Some(BeamCodeEpoch {
        module: "bench".to_owned(),
        version: Some("1".to_owned()),
        md5_hex: Some("abcd".to_owned()),
    });
    std::fs::write(
        beam.join("capture.json"),
        valid_record.to_json_pretty().unwrap(),
    )
    .unwrap();
    let mut mismatched = valid_record;
    mismatched.series[0].beam.as_mut().unwrap().runtime_source = "other_exporter".to_owned();
    std::fs::write(
        other_dir.path().join("capture.json"),
        mismatched.to_json_pretty().unwrap(),
    )
    .unwrap();
    let before = analyze(&beam, "beam_samples").unwrap();
    let after = analyze(other_dir.path(), "beam_samples").unwrap();
    assert!(hotlap::analysis::validate_diff_compatibility(&before.source, &after.source).is_err());
}

#[cfg(unix)]
#[test]
fn beam_join_status_rejects_fifo_and_symlink_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let beam = root.join("beam");
    std::fs::create_dir(&beam).unwrap();
    std::fs::write(beam.join("stacks.beam.samples.folded"), "app;worker 3\n").unwrap();
    let record = CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-beam-fifo".to_owned(),
        name: None,
        command: vec!["erl".to_owned()],
        cwd: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1_700_000_000_000,
        ended_at_unix_ms: Some(1_700_000_001_000),
        exit_status: Some(0),
        record_target: "beam_sidecar".to_owned(),
        series: vec![beam_series(
            "beam_samples",
            MeasurementQuantity::SampleCount,
            MeasurementUnit::Samples,
            ("beam", "hotlap_beam"),
            (1000, 2000),
            3,
            Some(beam_meta(BeamMetricKind::Counter, "inc-1", 100)),
        )],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    };
    std::fs::write(beam.join("capture.json"), record.to_json_pretty().unwrap()).unwrap();
    let status_path = beam.join("join-status.txt");
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&status_path)
        .status()
        .unwrap();
    assert!(mkfifo.success());
    assert!(hotlap::analysis::analyze_input(root, Some("beam_samples")).is_err());
    assert!(hotlap::analysis::analyze_input(&beam, Some("beam_samples")).is_err());
    std::fs::remove_file(&status_path).unwrap();

    let target = root.join("real-status.txt");
    std::fs::write(&target, "BEAM sidecar joined to native PID 4242.\n").unwrap();
    std::os::unix::fs::symlink(&target, &status_path).unwrap();
    assert!(hotlap::analysis::analyze_input(root, Some("beam_samples")).is_err());
    assert!(hotlap::analysis::analyze_input(&beam, Some("beam_samples")).is_err());

    // Parent prepare() must leave an invalidation marker that survives removal of run.json.
    std::fs::remove_file(&status_path).unwrap();
    std::fs::write(&status_path, "BEAM sidecar joined to native PID 4242.\n").unwrap();
    std::fs::write(
        root.join("run.json"),
        "{\"schema_version\":1,\"artifacts\":[\"beam/stacks.beam.samples.folded\"]}",
    )
    .unwrap();
    assert!(hotlap::analysis::analyze_input(root, None).is_ok());
    hotlap::artifacts::ArtifactLayout::new(root.to_path_buf())
        .prepare()
        .unwrap();
    assert!(!root.join("run.json").exists());
    assert!(hotlap::analysis::analyze_input(root, Some("beam_samples")).is_err());
    assert!(hotlap::analysis::analyze_input(&beam, Some("beam_samples")).is_err());

    // prepare() must replace a FIFO without blocking and replace a hard link via a new inode.
    std::fs::remove_file(&status_path).unwrap();
    let mkfifo2 = std::process::Command::new("mkfifo")
        .arg(&status_path)
        .status()
        .unwrap();
    assert!(mkfifo2.success());
    hotlap::artifacts::ArtifactLayout::new(root.to_path_buf())
        .prepare()
        .unwrap();
    assert!(std::fs::symlink_metadata(&status_path).unwrap().is_file());

    let unrelated = root.join("unrelated-keep.txt");
    std::fs::write(&unrelated, "do not overwrite\n").unwrap();
    std::fs::remove_file(&status_path).unwrap();
    std::fs::hard_link(&unrelated, &status_path).unwrap();
    hotlap::artifacts::ArtifactLayout::new(root.to_path_buf())
        .prepare()
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&unrelated).unwrap(),
        "do not overwrite\n"
    );
}

#[test]
fn publish_preserves_token_redacted_command_txt_and_validates_beam_metadata() {
    let argv = vec![
        "erl".to_owned(),
        "-setcookie".to_owned(),
        "secret-canary".to_owned(),
        "-noshell".to_owned(),
    ];
    let safe = hotlap::beam::detect::safe_command_line(&argv);
    assert_eq!(safe, "erl -setcookie [REDACTED] -noshell");
    let mut record = CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-bad-beam".to_owned(),
        name: None,
        command: argv,
        cwd: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1000,
        ended_at_unix_ms: Some(2000),
        exit_status: Some(0),
        record_target: "beam_sidecar".to_owned(),
        series: vec![beam_series(
            "mb",
            MeasurementQuantity::MailboxDepth,
            MeasurementUnit::Count,
            ("beam", "hotlap_beam"),
            (1000, 1000),
            7,
            Some(beam_meta(BeamMetricKind::Counter, "inc-1", 100)),
        )],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    };
    assert!(record.validate().is_err());
    record.series[0].beam.as_mut().unwrap().metric_kind = BeamMetricKind::Gauge;
    record.series[0]
        .beam
        .as_mut()
        .unwrap()
        .node
        .exec_incarnation = "   ".to_owned();
    assert!(record.validate().is_err());

    let parse_err = hotlap::cli_parse_output(&clap::Error::raw(
        clap::error::ErrorKind::UnknownArgument,
        "unexpected argument '--cookie=cli-canary' found\n",
    ));
    assert_eq!(parse_err.exit_code, 2);
    assert!(!parse_err.stderr.contains("cli-canary"));
    assert!(parse_err.stderr.ends_with('\n'));
}
