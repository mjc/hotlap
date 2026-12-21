use std::path::PathBuf;

use hotlap::backends::{ProfileCompletion, WorkloadOutcome};
use hotlap::capture::{
    CAPTURE_SCHEMA_VERSION, CaptureRecord, CaptureSummary, CaptureValidationError, ClockDomain,
    CollectionMethod, CollectorSource, CoverageInfo, CoverageStatus, ExecutionUnit,
    MeasurementQuantity, MeasurementSeries, MeasurementUnit, ProcessLifetime, RawRecordRef,
    SeriesObservation, StackCaptureMode, StackInfo, SumRejection, SymbolizationState, TimeWindow,
    Uncertainty, render_capture_summary_text,
};
use hotlap::cli::{Cli, PerfCallGraph, PerfEvent, ProfileKind};
use hotlap::manifest::{
    BackendName, DualCompletion, NativeMeasurement, RequestedControls, RunManifest,
};
use hotlap::parsers::xctrace::XctraceWeightUnit;
use hotlap::symbols::SymbolizerKind;
use hotlap::tools::{ToolSource, ToolVersion};

fn base_controls() -> RequestedControls {
    RequestedControls {
        frequency: 997,
        event: PerfEvent::CpuClock,
        call_graph: PerfCallGraph::Dwarf,
        symbols: true,
        symbolizer: SymbolizerKind::RustAddr2line,
        duration_secs: 3600,
    }
}

fn legacy_perf_manifest() -> RunManifest {
    RunManifest {
        name: Some("legacy-cpu".to_owned()),
        command: vec!["./app".to_owned(), "--work".to_owned()],
        cwd: PathBuf::from("/work/app"),
        profile_kind: ProfileKind::Cpu,
        requested_backend: BackendName::LinuxPerf,
        actual_backend: BackendName::LinuxPerf,
        fallback_reason: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1_700_000_000_000,
        ended_at_unix_ms: Some(1_700_000_002_500),
        exit_status: Some(0),
        requested_controls: base_controls(),
        measurement: Some(NativeMeasurement::Perf {
            frequency: 997,
            event: PerfEvent::CpuClock,
            call_graph: PerfCallGraph::Dwarf,
        }),
        record_target: "command".to_owned(),
        duration_secs: None,
        tool_versions: vec![ToolVersion {
            name: "perf".to_owned(),
            path: Some("/usr/bin/perf".to_owned()),
            source: Some(ToolSource::Path),
            version: Some("perf version 6.18".to_owned()),
            error: None,
        }],
        artifacts: vec![
            PathBuf::from("run.json"),
            PathBuf::from("profile.raw.perf.data"),
            PathBuf::from("stacks.folded"),
            PathBuf::from("summary.json"),
        ],
        diagnostics: vec!["direct perf parser used".to_owned()],
    }
}

#[allow(clippy::too_many_lines)]
fn native_plus_jfr_capture() -> CaptureRecord {
    let lifetime = ProcessLifetime {
        lifetime_id: Some("proc-jvm-1".to_owned()),
        pid: Some(4242),
        ppid: Some(100),
        executable: Some("/opt/jdk/bin/java".to_owned()),
        start_ns: Some(1_000),
        exit_ns: Some(2_000_001_000),
        exit_status: Some(0),
    };
    let window = TimeWindow {
        start_ns: Some(1_000),
        end_ns: Some(2_000_001_000),
        started_at_unix_ms: Some(1_700_000_010_000),
        ended_at_unix_ms: Some(1_700_000_012_000),
    };
    let clock = ClockDomain::Monotonic {
        source: Some("CLOCK_MONOTONIC".to_owned()),
    };

    let native_cpu = MeasurementSeries {
        id: "native_perf_cpu".to_owned(),
        quantity: MeasurementQuantity::CpuTime,
        unit: MeasurementUnit::Nanoseconds,
        method: CollectionMethod::Sampled {
            mechanism: "perf_event".to_owned(),
            frequency_hz: Some(997),
            interval_ns: Some(1_003_009),
        },
        source: CollectorSource {
            collector: "linux_perf".to_owned(),
            backend: Some(BackendName::LinuxPerf),
            runtime: None,
            scope: Some("cpu".to_owned()),
            event: Some("cpu-clock".to_owned()),
            tool_version: Some("perf version 6.18".to_owned()),
        },
        window: window.clone(),
        clock: clock.clone(),
        process: lifetime.clone(),
        execution_unit: ExecutionUnit::ProcessWide,
        stack: StackInfo {
            mode: StackCaptureMode::Dwarf,
            symbolized: SymbolizationState::Partial,
            notes: vec!["native frames only; JIT Java methods unresolved".to_owned()],
        },
        uncertainty: Uncertainty::SampledInterval {
            nominal_period: Some(1_003_009),
            relative_error_bound: Some(0.05),
        },
        coverage: CoverageInfo {
            status: CoverageStatus::Partial,
            observed_records: Some(231),
            dropped_records: Some(2),
            unresolved_frames: Some(19),
            total_value: Some(231_000_000),
            notes: vec!["2 lost records reported".to_owned()],
        },
        raw_refs: vec![RawRecordRef {
            artifact: PathBuf::from("profile.raw.perf.data"),
            record_id: None,
            offset: None,
            line: None,
            format: Some("perf.data".to_owned()),
        }],
        observations: vec![
            SeriesObservation {
                value: 148_000_000,
                window: Some(TimeWindow {
                    start_ns: Some(10_000),
                    end_ns: Some(1_000_000_000),
                    started_at_unix_ms: None,
                    ended_at_unix_ms: None,
                }),
                process: Some(lifetime.clone()),
                execution_unit: Some(ExecutionUnit::OsThread {
                    tid: Some(4243),
                    name: Some("worker-0".to_owned()),
                }),
                stack: vec!["start_thread".to_owned(), "jni_hot_loop".to_owned()],
                raw_ref: Some(RawRecordRef {
                    artifact: PathBuf::from("profile.raw.perf.data"),
                    record_id: Some("sample-17".to_owned()),
                    offset: Some(8192),
                    line: None,
                    format: Some("perf.data".to_owned()),
                }),
                uncertainty: None,
            },
            SeriesObservation {
                value: 83_000_000,
                window: Some(TimeWindow {
                    start_ns: Some(20_000),
                    end_ns: Some(1_500_000_000),
                    started_at_unix_ms: None,
                    ended_at_unix_ms: None,
                }),
                process: Some(lifetime.clone()),
                execution_unit: Some(ExecutionUnit::OsThread {
                    tid: Some(4244),
                    name: Some("worker-1".to_owned()),
                }),
                stack: vec!["start_thread".to_owned(), "0x7f001234".to_owned()],
                raw_ref: Some(RawRecordRef {
                    artifact: PathBuf::from("profile.raw.perf.data"),
                    record_id: Some("sample-42".to_owned()),
                    offset: Some(16384),
                    line: None,
                    format: Some("perf.data".to_owned()),
                }),
                uncertainty: None,
            },
        ],
    };

    let jfr_exec = MeasurementSeries {
        id: "jfr_execution".to_owned(),
        quantity: MeasurementQuantity::CpuTime,
        unit: MeasurementUnit::Nanoseconds,
        method: CollectionMethod::Sampled {
            mechanism: "jdk.ExecutionSample".to_owned(),
            frequency_hz: None,
            interval_ns: Some(10_000_000),
        },
        source: CollectorSource {
            collector: "jfr".to_owned(),
            backend: None,
            runtime: Some("jvm".to_owned()),
            scope: Some("cpu".to_owned()),
            event: Some("jdk.ExecutionSample".to_owned()),
            tool_version: Some("OpenJDK 21".to_owned()),
        },
        window: window.clone(),
        clock: clock.clone(),
        process: lifetime.clone(),
        execution_unit: ExecutionUnit::RuntimeThread {
            runtime: "jvm".to_owned(),
            thread_id: None,
            name: None,
        },
        stack: StackInfo {
            mode: StackCaptureMode::RuntimeFrames,
            symbolized: SymbolizationState::Complete,
            notes: vec!["safepoint-biased Java execution sampling".to_owned()],
        },
        uncertainty: Uncertainty::SampledInterval {
            nominal_period: Some(10_000_000),
            relative_error_bound: None,
        },
        coverage: CoverageInfo {
            status: CoverageStatus::Complete,
            observed_records: Some(200),
            dropped_records: Some(0),
            unresolved_frames: Some(0),
            total_value: Some(2_000_000_000),
            notes: vec!["weighted by 10ms JFR execution sample interval".to_owned()],
        },
        raw_refs: vec![RawRecordRef {
            artifact: PathBuf::from("profile.raw.jfr"),
            record_id: Some("chunk-1".to_owned()),
            offset: None,
            line: None,
            format: Some("jfr".to_owned()),
        }],
        observations: vec![
            SeriesObservation {
                value: 1_500_000_000,
                window: None,
                process: None,
                execution_unit: None,
                stack: vec![
                    "com.example.App.main".to_owned(),
                    "com.example.App.hotMethod".to_owned(),
                ],
                raw_ref: Some(RawRecordRef {
                    artifact: PathBuf::from("profile.raw.jfr"),
                    record_id: Some("evt-1".to_owned()),
                    offset: Some(4096),
                    line: None,
                    format: Some("jfr".to_owned()),
                }),
                uncertainty: None,
            },
            SeriesObservation {
                value: 500_000_000,
                window: None,
                process: None,
                execution_unit: None,
                stack: vec![
                    "com.example.App.main".to_owned(),
                    "com.example.App.parseInput".to_owned(),
                ],
                raw_ref: Some(RawRecordRef {
                    artifact: PathBuf::from("profile.raw.jfr"),
                    record_id: Some("evt-2".to_owned()),
                    offset: Some(5120),
                    line: None,
                    format: Some("jfr".to_owned()),
                }),
                uncertainty: None,
            },
        ],
    };

    let denied_offcpu = MeasurementSeries {
        id: "offcpu_denied".to_owned(),
        quantity: MeasurementQuantity::OffCpuWait,
        unit: MeasurementUnit::Nanoseconds,
        method: CollectionMethod::Unknown {
            reason: Some("scheduler tracepoint denied without privileges".to_owned()),
        },
        source: CollectorSource {
            collector: "offcpu".to_owned(),
            backend: Some(BackendName::Offcpu),
            runtime: None,
            scope: Some("offcpu".to_owned()),
            event: None,
            tool_version: None,
        },
        window,
        clock,
        process: lifetime,
        execution_unit: ExecutionUnit::Unknown,
        stack: StackInfo {
            mode: StackCaptureMode::None,
            symbolized: SymbolizationState::NotApplicable,
            notes: vec![
                "collector unavailable; missing data must not be treated as zero".to_owned(),
            ],
        },
        uncertainty: Uncertainty::Unknown {
            reason: Some("collector did not run".to_owned()),
        },
        coverage: CoverageInfo {
            status: CoverageStatus::Unavailable,
            observed_records: None,
            dropped_records: None,
            unresolved_frames: None,
            total_value: None,
            notes: vec!["permission denied".to_owned()],
        },
        raw_refs: Vec::new(),
        observations: Vec::new(),
    };

    CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-native-jfr-fixture".to_owned(),
        name: Some("jvm-native-plus-jfr".to_owned()),
        command: vec!["java".to_owned(), "-jar".to_owned(), "app.jar".to_owned()],
        cwd: Some(PathBuf::from("/work/jvm")),
        platform: "linux".to_owned(),
        started_at_unix_ms: 1_700_000_010_000,
        ended_at_unix_ms: Some(1_700_000_012_000),
        exit_status: Some(0),
        record_target: "command".to_owned(),
        series: vec![native_cpu, jfr_exec, denied_offcpu],
        diagnostics: vec!["offcpu unavailable: permission denied".to_owned()],
        legacy_manifest: None,
    }
}

#[allow(clippy::too_many_lines)]
fn disjoint_series_fixture() -> CaptureRecord {
    let clock = ClockDomain::Monotonic {
        source: Some("CLOCK_MONOTONIC".to_owned()),
    };
    let make = |id: &str,
                collector: &str,
                scope: &str,
                quantity: MeasurementQuantity,
                unit: MeasurementUnit,
                method: CollectionMethod,
                clock: ClockDomain,
                lifetime_id: Option<&str>,
                start_ns: Option<u64>,
                end_ns: Option<u64>,
                execution_unit: ExecutionUnit,
                status: CoverageStatus,
                total_value: Option<u64>,
                dropped_records: Option<u64>| MeasurementSeries {
        id: id.to_owned(),
        quantity,
        unit,
        method,
        source: CollectorSource {
            collector: collector.to_owned(),
            backend: None,
            runtime: None,
            scope: Some(scope.to_owned()),
            event: None,
            tool_version: None,
        },
        window: TimeWindow {
            start_ns,
            end_ns,
            started_at_unix_ms: None,
            ended_at_unix_ms: None,
        },
        clock,
        process: ProcessLifetime {
            lifetime_id: lifetime_id.map(str::to_owned),
            pid: Some(100),
            ppid: None,
            executable: Some("worker".to_owned()),
            start_ns: None,
            exit_ns: None,
            exit_status: Some(0),
        },
        execution_unit,
        stack: StackInfo {
            mode: StackCaptureMode::Dwarf,
            symbolized: SymbolizationState::Complete,
            notes: Vec::new(),
        },
        uncertainty: Uncertainty::SampledInterval {
            nominal_period: None,
            relative_error_bound: None,
        },
        coverage: CoverageInfo {
            status,
            observed_records: total_value,
            dropped_records,
            unresolved_frames: Some(0),
            total_value,
            notes: Vec::new(),
        },
        raw_refs: Vec::new(),
        observations: Vec::new(),
    };
    let sampled = || CollectionMethod::Sampled {
        mechanism: "perf_event".to_owned(),
        frequency_hz: Some(997),
        interval_ns: None,
    };
    let exact = || CollectionMethod::Exact {
        mechanism: "tracepoint".to_owned(),
    };

    CaptureRecord {
        schema_version: CAPTURE_SCHEMA_VERSION,
        capture_id: "cap-sum-matrix".to_owned(),
        name: None,
        command: vec!["worker".to_owned()],
        cwd: None,
        platform: "linux".to_owned(),
        started_at_unix_ms: 1000,
        ended_at_unix_ms: Some(2000),
        exit_status: Some(0),
        record_target: "command".to_owned(),
        series: vec![
            make(
                "tid_1",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-1"),
                Some(0),
                Some(1000),
                ExecutionUnit::OsThread {
                    tid: Some(1),
                    name: None,
                },
                CoverageStatus::Complete,
                Some(400),
                Some(0),
            ),
            make(
                "tid_2",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-1"),
                Some(0),
                Some(1000),
                ExecutionUnit::OsThread {
                    tid: Some(2),
                    name: None,
                },
                CoverageStatus::Partial,
                Some(350),
                Some(1),
            ),
            make(
                "win_1",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-1"),
                Some(0),
                Some(500),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(200),
                Some(0),
            ),
            make(
                "win_2",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-1"),
                Some(500),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(300),
                Some(0),
            ),
            make(
                "win_overlap",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-1"),
                Some(400),
                Some(900),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(250),
                Some(0),
            ),
            make(
                "other_proc",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-2"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(100),
                Some(0),
            ),
            make(
                "cycles",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Cycles,
                sampled(),
                clock.clone(),
                Some("proc-2"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(50),
                Some(0),
            ),
            make(
                "wait",
                "linux_perf",
                "cpu",
                MeasurementQuantity::OffCpuWait,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-2"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(50),
                Some(0),
            ),
            make(
                "exact_cpu",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                exact(),
                clock.clone(),
                Some("proc-2"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(50),
                Some(0),
            ),
            make(
                "jfr_cpu",
                "jfr",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-2"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(50),
                Some(0),
            ),
            make(
                "other_scope",
                "linux_perf",
                "os_threads",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-2"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(50),
                Some(0),
            ),
            make(
                "unknown_clock_a",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                ClockDomain::Unknown,
                None,
                None,
                None,
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(10),
                Some(0),
            ),
            make(
                "unknown_clock_b",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                ClockDomain::Unknown,
                None,
                None,
                None,
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(20),
                Some(0),
            ),
            make(
                "unavailable",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-3"),
                Some(0),
                Some(1000),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Unavailable,
                None,
                None,
            ),
            make(
                "overflow_a",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock.clone(),
                Some("proc-4"),
                Some(0),
                Some(10),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(u64::MAX),
                Some(0),
            ),
            make(
                "overflow_b",
                "linux_perf",
                "cpu",
                MeasurementQuantity::CpuTime,
                MeasurementUnit::Nanoseconds,
                sampled(),
                clock,
                Some("proc-5"),
                Some(0),
                Some(10),
                ExecutionUnit::ProcessWide,
                CoverageStatus::Complete,
                Some(1),
                Some(0),
            ),
        ],
        diagnostics: Vec::new(),
        legacy_manifest: None,
    }
}

#[test]
fn round_trips_legacy_single_source_and_dual_manifests() {
    let perf_manifest = legacy_perf_manifest();
    let perf_json = serde_json::to_string(&perf_manifest).expect("serialize legacy manifest");
    let decoded_manifest: RunManifest =
        serde_json::from_str(&perf_json).expect("deserialize legacy manifest");
    assert_eq!(decoded_manifest, perf_manifest);

    let capture = CaptureRecord::from_legacy_manifest(&decoded_manifest);
    let encoded = capture.to_json_pretty().expect("serialize capture");
    let round_tripped = CaptureRecord::from_json_str(&encoded).expect("round-trip capture");
    assert_eq!(round_tripped, capture);
    assert_eq!(round_tripped.schema_version, CAPTURE_SCHEMA_VERSION);
    assert_eq!(round_tripped.series.len(), 1);
    assert_eq!(round_tripped.series[0].clock, ClockDomain::Unknown);
    assert_eq!(round_tripped.series[0].process.lifetime_id, None);
    assert_eq!(round_tripped.series[0].unit, MeasurementUnit::Unknown);
    assert_eq!(
        round_tripped.series[0].coverage.status,
        CoverageStatus::Unknown
    );
    assert_eq!(round_tripped.series[0].raw_refs.len(), 4);
    assert_eq!(round_tripped.legacy_manifest, Some(perf_manifest));

    let xctrace_manifest = RunManifest {
        profile_kind: ProfileKind::Cpu,
        requested_backend: BackendName::MacosXctrace,
        actual_backend: BackendName::MacosXctrace,
        platform: "macos".to_owned(),
        measurement: Some(NativeMeasurement::Xctrace {
            template: "Time Profiler".to_owned(),
            weight_unit: XctraceWeightUnit::Nanoseconds,
        }),
        ..legacy_perf_manifest()
    };
    let xc_cap = CaptureRecord::from_legacy_manifest(&xctrace_manifest);
    assert_eq!(xc_cap.series[0].unit, MeasurementUnit::Nanoseconds);
    assert_eq!(xc_cap.series[0].quantity, MeasurementQuantity::CpuTime);
    assert_eq!(
        CaptureRecord::from_json_str(&xc_cap.to_json_pretty().unwrap()).unwrap(),
        xc_cap
    );

    let dual_manifest = RunManifest {
        profile_kind: ProfileKind::Async,
        requested_backend: BackendName::TokioConsole,
        actual_backend: BackendName::TokioConsole,
        record_target: "command_dual".to_owned(),
        measurement: Some(NativeMeasurement::AsyncRuntime {
            runtime: "tokio".to_owned(),
            collector: "console_subscriber".to_owned(),
            scope: "tasks".to_owned(),
            unit: "nanoseconds".to_owned(),
            method: "grpc_watch_updates".to_owned(),
            dual_completion: Some(DualCompletion {
                tasks: ProfileCompletion {
                    recorder_status: Some(0),
                    workload: WorkloadOutcome::Unobserved,
                    cancellation_signal: None,
                },
                os_threads: ProfileCompletion {
                    recorder_status: Some(0),
                    workload: WorkloadOutcome::DurationLimited,
                    cancellation_signal: None,
                },
                exit_code: 0,
            }),
        }),
        ..legacy_perf_manifest()
    };
    let dual_cap = CaptureRecord::from_legacy_manifest(&dual_manifest);
    assert_eq!(dual_cap.series.len(), 2);
    assert_eq!(dual_cap.series[0].id, "tasks");
    assert_eq!(dual_cap.series[1].id, "os_threads");
    assert_eq!(dual_cap.series[1].coverage.status, CoverageStatus::Partial);
    assert_eq!(
        CaptureRecord::from_json_str(&dual_cap.to_json_pretty().unwrap()).unwrap(),
        dual_cap
    );
}

#[test]
fn round_trips_native_plus_jfr_capture_with_unknown_and_unavailable_series() {
    let capture = native_plus_jfr_capture();
    let json = capture.to_json_pretty().expect("serialize native+jfr");
    let decoded = CaptureRecord::from_json_str(&json).expect("deserialize native+jfr");
    assert_eq!(decoded, capture);
    assert_eq!(decoded.series.len(), 3);
    assert_eq!(decoded.series[0].source.collector, "linux_perf");
    assert_eq!(decoded.series[1].source.collector, "jfr");
    assert_eq!(decoded.series[1].source.runtime.as_deref(), Some("jvm"));
    assert_eq!(
        decoded.series[2].coverage.status,
        CoverageStatus::Unavailable
    );
    assert_eq!(decoded.series[2].coverage.total_value, None);

    // Native + JFR both report cpu_time in nanoseconds for the same JVM process; summing must fail.
    let err = decoded
        .try_sum_series(&["native_perf_cpu", "jfr_execution"])
        .expect_err("must reject native + JFR sum");
    assert!(matches!(err, SumRejection::IncompatibleCollector { .. }));
}

#[test]
fn rejects_incompatible_or_overlapping_sums_and_allows_disjoint_populations() {
    let cap = disjoint_series_fixture();

    // Positive: disjoint OS threads on the same process/collector/clock.
    let thread_sum = cap
        .try_sum_series(&["tid_1", "tid_2"])
        .expect("disjoint threads should sum");
    assert_eq!(thread_sum.total, 750);
    assert!(thread_sum.has_partial_coverage);
    assert_eq!(thread_sum.dropped_records, Some(1));

    // Positive: contiguous non-overlapping windows [0, 500) and [500, 1000).
    let window_sum = cap
        .try_sum_series(&["win_1", "win_2"])
        .expect("disjoint windows should sum");
    assert_eq!(window_sum.total, 500);
    assert!(!window_sum.has_partial_coverage);

    // Positive: distinct process lifetimes.
    let proc_sum = cap
        .try_sum_series(&["win_1", "other_proc"])
        .expect("disjoint process lifetimes should sum");
    assert_eq!(proc_sum.total, 300);

    // Negative matrix.
    assert!(matches!(
        cap.try_sum_series(&[]),
        Err(SumRejection::EmptySelection)
    ));
    assert!(matches!(
        cap.try_sum_series(&["missing"]),
        Err(SumRejection::UnknownSeriesId { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["tid_1", "tid_1"]),
        Err(SumRejection::DuplicateSeriesId { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["win_1", "win_overlap"]),
        Err(SumRejection::OverlappingOrAmbiguousPopulation { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["other_proc", "cycles"]),
        Err(SumRejection::IncompatibleUnit { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["other_proc", "wait"]),
        Err(SumRejection::IncompatibleQuantity { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["other_proc", "exact_cpu"]),
        Err(SumRejection::IncompatibleMethod { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["other_proc", "jfr_cpu"]),
        Err(SumRejection::IncompatibleCollector { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["other_proc", "other_scope"]),
        Err(SumRejection::IncompatibleScope { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["other_proc", "unknown_clock_a"]),
        Err(SumRejection::IncompatibleClock { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["unknown_clock_a", "unknown_clock_b"]),
        Err(SumRejection::OverlappingOrAmbiguousPopulation { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["unavailable"]),
        Err(SumRejection::MissingCoverageValue { .. })
    ));
    assert!(matches!(
        cap.try_sum_series(&["overflow_a", "overflow_b"]),
        Err(SumRejection::ArithmeticOverflow { .. })
    ));
}

#[test]
fn cli_and_json_summaries_use_identical_denominators() {
    let dir = tempfile::tempdir().expect("tempdir");
    let capture = native_plus_jfr_capture();
    std::fs::write(
        dir.path().join("capture.json"),
        capture.to_json_pretty().expect("serialize capture"),
    )
    .expect("write capture.json");

    let json_cli = Cli::parse_from([
        "hotlap",
        "plumbing",
        "summarize",
        "--json",
        dir.path().to_str().unwrap(),
    ]);
    let json_out = hotlap::run_parsed_cli(json_cli).expect("summarize --json");
    assert_eq!(json_out.exit_code, 0);
    let summary: CaptureSummary =
        serde_json::from_str(&json_out.stdout).expect("parse capture summary JSON");

    let text_cli = Cli::parse_from([
        "hotlap",
        "plumbing",
        "summarize",
        dir.path().to_str().unwrap(),
    ]);
    let text_out = hotlap::run_parsed_cli(text_cli).expect("summarize text");
    assert_eq!(text_out.exit_code, 0);
    assert_eq!(text_out.stdout, render_capture_summary_text(&summary));

    assert_eq!(summary.series[0].denominator, Some(231_000_000));
    assert!(
        text_out
            .stdout
            .contains("denominator: 231000000 nanoseconds")
    );
    assert!(
        text_out
            .stdout
            .contains("jni_hot_loop: 148000000/231000000 (64.07%)")
    );

    assert_eq!(summary.series[1].denominator, Some(2_000_000_000));
    assert!(
        text_out
            .stdout
            .contains("com.example.App.hotMethod: 1500000000/2000000000 (75.00%)")
    );

    assert_eq!(summary.series[2].denominator, None);
    assert!(text_out.stdout.contains("denominator: unknown"));
    assert!(!text_out.stdout.contains("denominator: 0"));
}

#[test]
fn validation_rejects_bad_schema_duplicates_inverted_windows_and_unavailable_data() {
    let mut bad_version = native_plus_jfr_capture();
    bad_version.schema_version = 99;
    assert!(matches!(
        bad_version.validate(),
        Err(CaptureValidationError::UnsupportedSchemaVersion { found: 99, .. })
    ));

    let mut dup = native_plus_jfr_capture();
    let first_id = dup.series[0].id.clone();
    dup.series[1].id = first_id;
    assert!(matches!(
        dup.validate(),
        Err(CaptureValidationError::DuplicateSeriesId { .. })
    ));

    let mut inverted = native_plus_jfr_capture();
    inverted.series[0].window.start_ns = Some(500);
    inverted.series[0].window.end_ns = Some(100);
    assert!(matches!(
        inverted.validate(),
        Err(CaptureValidationError::InvalidWindow { .. })
    ));

    let mut bad_lifetime = native_plus_jfr_capture();
    bad_lifetime.series[0].process.start_ns = Some(500);
    bad_lifetime.series[0].process.exit_ns = Some(100);
    assert!(matches!(
        bad_lifetime.validate(),
        Err(CaptureValidationError::InvalidProcessLifetime { .. })
    ));

    let mut bad_uncertainty = native_plus_jfr_capture();
    bad_uncertainty.series[0].uncertainty = Uncertainty::SampledInterval {
        nominal_period: None,
        relative_error_bound: Some(f64::NAN),
    };
    assert!(matches!(
        bad_uncertainty.validate(),
        Err(CaptureValidationError::InvalidUncertainty { .. })
    ));

    let mut fake_unavail = native_plus_jfr_capture();
    fake_unavail.series[2].coverage.total_value = Some(0);
    assert!(matches!(
        fake_unavail.validate(),
        Err(CaptureValidationError::UnavailableSeriesHasData { .. })
    ));
}
