use hotlap::beam::capture::BeamCodeEpoch;
use hotlap::beam::diagnostics::{
    ProcessObservation, RequestSpan, TprofMode, correlate_request_spans, parse_lcnt_reader,
    parse_tprof_reader,
};
use hotlap::beam::jit::{
    JpPerfMode, SourceEpochError, evaluate_frame_pointer_coverage, evaluate_jpperf_gate,
    read_beam_perf_map_reader, verify_code_epoch,
};
use hotlap::beam::memory::{
    CarrierUtilization, ErtsMemoryBreakdown, GcBehavior, RefcBinaryCandidate, classify_gc_behavior,
    rank_refc_binary_candidates,
};

#[test]
fn jpperf_gate_never_silently_enables_and_flags_wx_risk() {
    let disabled = evaluate_jpperf_gate(&["erl".to_owned(), "-noshell".to_owned()], &[]);
    assert_eq!(disabled.mode, JpPerfMode::Disabled);
    assert!(!disabled.silent_enable_allowed);
    assert!(!disabled.single_mapped_wx);

    let enabled = evaluate_jpperf_gate(&["erl".to_owned()], &[("ERL_ZFLAGS", "+JPperf true")]);
    assert_eq!(enabled.mode, JpPerfMode::EnabledWithWxRisk);
    assert!(enabled.single_mapped_wx);
    assert!(!enabled.silent_enable_allowed);
    assert_ne!(enabled.warnings, Vec::<String>::new());

    let conflict = evaluate_jpperf_gate(
        &["erl".to_owned(), "+JPperf".to_owned(), "true".to_owned()],
        &[("ERL_FLAGS", "+JPperf false")],
    );
    assert_eq!(conflict.mode, JpPerfMode::Unknown);
}

#[test]
fn beam_perf_map_and_code_epoch_verify_symbols_and_reject_stale_generations() {
    let map = concat!(
        "0x1000 0x40 $Elixir.MyApp.Orders:handle_call/3\n",
        "0x2000 0x20 gen_server:loop/7\n",
        "bad line skipped\n"
    );
    let idx = read_beam_perf_map_reader(map.as_bytes(), &["Elixir.MyApp."], 100).unwrap();
    assert_eq!(idx.len(), 2);
    assert_eq!(idx.skipped_lines, 1);
    let (entry, off) = idx.resolve(0x1018).unwrap();
    assert_eq!(off, 0x18);
    assert_eq!(entry.symbol.display, "MyApp.Orders.handle_call/3");
    assert!(idx.resolve(0x1040).is_none());

    let fp = evaluate_frame_pointer_coverage(100, 90, 6, 4);
    assert!(fp.sufficient_for_call_chains);
    let fp_bad = evaluate_frame_pointer_coverage(100, 40, 50, 10);
    assert!(!fp_bad.sufficient_for_call_chains);

    let e1 = BeamCodeEpoch {
        module: "bench".to_owned(),
        version: Some("1".to_owned()),
        md5_hex: Some("aaaa".to_owned()),
    };
    let e2 = BeamCodeEpoch {
        module: "bench".to_owned(),
        version: Some("2".to_owned()),
        md5_hex: Some("aaaa".to_owned()),
    };
    assert!(verify_code_epoch(&e1, &e1).is_ok());
    assert!(matches!(
        verify_code_epoch(&e1, &e2),
        Err(SourceEpochError::VersionMismatch { .. })
    ));
}

#[test]
fn memory_candidates_never_double_count_and_gc_distinguishes_churn_from_retention() {
    let mem = ErtsMemoryBreakdown {
        total_bytes: 1000,
        processes_bytes: 400,
        system_bytes: 600,
        atom_bytes: 100,
        binary_bytes: 200,
        code_bytes: 200,
        ets_bytes: 100,
        separated_from_native_heap: true,
    };
    assert!(mem.subcategories_fit_total());
    let cu = CarrierUtilization::new("binary_alloc", 500, 1000);
    assert_eq!(cu.utilization, Some(0.5));
    assert_eq!(
        CarrierUtilization::new("invalid", 1001, 1000).utilization,
        None
    );

    let report = rank_refc_binary_candidates(
        vec![
            RefcBinaryCandidate {
                pid: "<0.1.0>".to_owned(),
                registered_name: None,
                refc_count: 2,
                referenced_bytes: 4096,
                shared_candidate: false,
            },
            RefcBinaryCandidate {
                pid: "<0.2.0>".to_owned(),
                registered_name: Some("holder".to_owned()),
                refc_count: 5,
                referenced_bytes: 8192,
                shared_candidate: false,
            },
        ],
        10,
    );
    assert_eq!(report.exclusive_total_bytes, None);
    assert!(report.candidates.iter().all(|c| c.shared_candidate));
    assert_eq!(report.candidates[0].pid, "<0.2.0>");

    let churn = classify_gc_behavior(
        100,
        200,
        (10, 40),
        (100, 2_000_000),
        (10_000_000, 10_100_000),
    );
    assert_eq!(churn.behavior, GcBehavior::GcChurn);
    let growth = classify_gc_behavior(100, 200, (10, 12), (100, 200), (10_000_000, 13_000_000));
    assert_eq!(growth.behavior, GcBehavior::RetentionGrowth);
    let invalid = classify_gc_behavior(200, 100, (10, 12), (100, 200), (10, 20));
    assert_eq!(invalid.behavior, GcBehavior::InsufficientData);
}

#[test]
fn diagnostics_parsers_and_span_correlation_stay_bounded_and_non_causal() {
    let tprof = "Elixir.MyApp.Work:run/1 100 4500\n# comment\ngen_server:loop/7 5 90\nbad\n";
    let parsed =
        parse_tprof_reader(tprof.as_bytes(), TprofMode::CallTime, &["Elixir.MyApp."]).unwrap();
    assert_eq!(parsed.entries.len(), 2);
    assert_eq!(parsed.skipped_lines, 1);
    assert_eq!(parsed.entries[0].symbol.display, "MyApp.Work.run/1");
    assert_eq!(parsed.entries[0].unit, "microseconds");

    let lcnt = "run_queue 1000 50 420\nproc_main 200 2 10\n";
    let lcnt_report = parse_lcnt_reader(lcnt.as_bytes()).unwrap();
    assert_eq!(lcnt_report.locks[0].lock, "run_queue");
    assert!(lcnt_report.locks[0].collision_ratio > 0.04);

    let spans = vec![RequestSpan {
        span_id: "req-1".to_owned(),
        node: "n@host".to_owned(),
        vm_incarnation: "run-1".to_owned(),
        clock_domain: "vm-mono-1".to_owned(),
        pid: "<0.9.0>".to_owned(),
        start_ns: 100,
        end_ns: 300,
    }];
    let mut obs = vec![
        ProcessObservation {
            node: "n@host".to_owned(),
            vm_incarnation: "run-1".to_owned(),
            clock_domain: "vm-mono-1".to_owned(),
            pid: "<0.9.0>".to_owned(),
            monotonic_ns: 150,
            mailbox_depth: 12,
        },
        ProcessObservation {
            node: "other@host".to_owned(),
            vm_incarnation: "run-2".to_owned(),
            clock_domain: "vm-mono-2".to_owned(),
            pid: "<0.9.0>".to_owned(),
            monotonic_ns: 150,
            mailbox_depth: 99,
        },
    ];
    obs.push(ProcessObservation {
        monotonic_ns: spans[0].end_ns,
        mailbox_depth: 98,
        ..obs[0].clone()
    });
    let corr = correlate_request_spans(&spans, &obs).unwrap();
    assert_eq!(corr[0].overlapping_observations, 1);
    assert_eq!(corr[0].peak_mailbox_depth, Some(12));
    assert_eq!(corr[0].causal_claim, "temporal_overlap_only");
}

#[test]
fn foundation_round_one_regressions_hold() {
    let dump_gate = evaluate_jpperf_gate(
        &["erl".to_owned(), "+JPperf".to_owned(), "dump".to_owned()],
        &[],
    );
    assert_eq!(dump_gate.mode, JpPerfMode::EnabledWithWxRisk);
    assert!(dump_gate.single_mapped_wx);

    let single_eq = evaluate_jpperf_gate(&["erl".to_owned(), "+JMsingle=true".to_owned()], &[]);
    assert!(single_eq.single_mapped_wx);

    let unterminated = "0x1000 0x40 my_mod:part";
    let idx = read_beam_perf_map_reader(unterminated.as_bytes(), &[], 100).unwrap();
    assert_eq!(idx.len(), 0);
    assert!(idx.truncated_tail_dropped);

    let multispace = "  0x1000   0x20\tgen_server:loop/7\n";
    let idx2 = read_beam_perf_map_reader(multispace.as_bytes(), &[], 100).unwrap();
    assert_eq!(idx2.len(), 1);
    assert_eq!(
        idx2.resolve(0x1000).unwrap().0.symbol.display,
        "gen_server:loop/7"
    );

    let empty_md5 = BeamCodeEpoch {
        module: "bench".to_owned(),
        version: Some("1".to_owned()),
        md5_hex: Some("   ".to_owned()),
    };
    assert!(matches!(
        verify_code_epoch(&empty_md5, &empty_md5),
        Err(SourceEpochError::MissingDigest { .. })
    ));

    let overflow_mem = ErtsMemoryBreakdown {
        total_bytes: u64::MAX,
        processes_bytes: u64::MAX,
        system_bytes: 1,
        ..ErtsMemoryBreakdown::default()
    };
    assert!(!overflow_mem.subcategories_fit_total());

    let bad_sys_mem = ErtsMemoryBreakdown {
        total_bytes: 1000,
        processes_bytes: 400,
        system_bytes: 600,
        binary_bytes: 700,
        ..ErtsMemoryBreakdown::default()
    };
    assert!(!bad_sys_mem.subcategories_fit_total());

    assert_eq!(
        CarrierUtilization::new("binary_alloc", 200, 100).utilization,
        None
    );

    let neg_gc = classify_gc_behavior(-200, -100, (1, 20), (10, 20), (1000, 1000));
    assert_eq!(neg_gc.behavior, GcBehavior::GcChurn);

    let spaced_tprof = "'my mod':'my fun'/1 10 500\n";
    let tprof_report =
        parse_tprof_reader(spaced_tprof.as_bytes(), TprofMode::CallTime, &[]).unwrap();
    assert_eq!(tprof_report.entries.len(), 1);
    assert_eq!(tprof_report.entries[0].calls, 10);
    assert_eq!(tprof_report.entries[0].measurement, 500);

    let bad_lcnt = "run_queue 10 50 100\n";
    let lcnt_report = parse_lcnt_reader(bad_lcnt.as_bytes()).unwrap();
    assert_eq!(lcnt_report.locks, []);
    assert_eq!(lcnt_report.skipped_lines, 1);
}
