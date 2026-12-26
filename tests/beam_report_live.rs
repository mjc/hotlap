use hotlap::beam::capture::SidecarLimits;
use hotlap::beam::report::{analyze_beam_sidecar_reader, write_beam_artifacts};

#[test]
fn parses_beam_sidecar_and_writes_unified_multilane_artifacts() {
    let jsonl = concat!(
        r#"{"schema_version":1,"kind":"header","exec_incarnation":"beam-42-1","node":"my_app@host","os_pid":42,"otp_release":"29","erts_version":"17.1.3","jit_mode":"jit","schedulers":8,"dirty_cpu":8,"dirty_io":10,"monotonic_ns":1000}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","exec_incarnation":"beam-42-1","monotonic_ns":1000,"pid":"<0.10.0>","registered_name":"orders","initial_call":"Elixir.MyApp.Orders:start_link/1","current_function":"Elixir.MyApp.Orders:handle_call/3","reductions":1000,"message_queue_len":2,"memory_bytes":4096,"status":"running","stack":["Elixir.MyApp.Orders:handle_call/3","gen_server:loop/7"]}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","exec_incarnation":"beam-42-1","monotonic_ns":2000,"pid":"<0.10.0>","registered_name":"orders","initial_call":"Elixir.MyApp.Orders:start_link/1","current_function":"Elixir.MyApp.Orders:handle_call/3","reductions":5500,"message_queue_len":9,"memory_bytes":8192,"status":"runnable","stack":["Elixir.MyApp.Orders:handle_call/3","gen_server:loop/7"]}"#,
        "\n",
        r#"{"schema_version":1,"kind":"memory_snapshot","exec_incarnation":"beam-42-1","monotonic_ns":1000,"total":10000,"processes":4000,"system":6000,"atom":1000,"binary":500,"code":3000,"ets":1500,"gc_count":10,"gc_words":200}"#,
        "\n",
        r#"{"schema_version":1,"kind":"memory_snapshot","exec_incarnation":"beam-42-1","monotonic_ns":2000,"total":14000,"processes":6000,"system":8000,"atom":1000,"binary":1500,"code":3000,"ets":2500,"gc_count":14,"gc_words":900}"#,
        "\n",
        r#"{"schema_version":1,"kind":"ets_snapshot","exec_incarnation":"beam-42-1","monotonic_ns":2000,"table":"sessions","size":128,"memory_words":2048}"#,
        "\n",
        r#"{"schema_version":1,"kind":"scheduler_msacc","exec_incarnation":"beam-42-1","monotonic_ns":1000,"scheduler_class":"normal","scheduler_id":1,"busy":0,"wait":0,"aux":0,"gc":0,"nif":0}"#,
        "\n",
        r#"{"schema_version":1,"kind":"scheduler_msacc","exec_incarnation":"beam-42-1","monotonic_ns":2000,"scheduler_class":"normal","scheduler_id":1,"busy":500,"wait":200,"aux":50,"gc":40,"nif":10}"#,
        "\n",
        r#"{"schema_version":1,"kind":"footer","monotonic_ns":2100,"samples_emitted":2,"dropped_procs":0}"#,
        "\n"
    );

    let report = analyze_beam_sidecar_reader(
        jsonl.as_bytes(),
        &["Elixir.MyApp."],
        SidecarLimits::default(),
    )
    .unwrap();
    assert_eq!(report.processes.len(), 1);
    assert_eq!(report.processes[0].reduction_delta, 4500);
    assert_eq!(report.processes[0].peak_mailbox_depth, 9);
    assert_eq!(report.memory.gc_count_delta, 4);
    assert_eq!(report.memory.gc_words_delta, 700);
    assert_eq!(report.ets_tables[0].table, "sessions");
    assert_eq!(report.schedulers.len(), 1);
    assert_eq!(report.schedulers[0].busy_ticks, 500);
    assert!(
        report
            .stacks_folded
            .contains("beam_process:orders;gen_server:loop/7;MyApp.Orders.handle_call/3")
    );
    assert!(report.text().contains("reds+=4500"));
    assert!(report.text().contains("separate from native heap"));
    assert!(report.busy_folded.contains("beam_process:<0.10.0> 4500"));
    assert!(
        report.scheduled_folded.is_empty(),
        "mailbox is a gauge, not a sum"
    );

    let dir = tempfile::tempdir().unwrap();
    let raw_input = dir.path().join("profile.raw.beam.jsonl");
    std::fs::write(&raw_input, jsonl).unwrap();
    let layout = write_beam_artifacts(&report, dir.path(), "cap-test", 1_700_000_000_000).unwrap();
    assert!(raw_input.is_file(), "raw sidecar input must be preserved");
    assert!(!layout.stacks_folded().exists());
    assert!(
        std::fs::read_to_string(dir.path().join("stacks.beam.samples.folded"))
            .unwrap()
            .contains(" 2\n")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("stacks.beam.reductions.folded"))
            .unwrap()
            .trim(),
        "beam_process:<0.10.0> 4500"
    );
    assert!(layout.summary_txt().is_file());
    assert!(layout.summary_json().is_file());
    assert!(layout.capture_json().is_file());
    let svg = std::fs::read_to_string(layout.flamegraph_svg()).unwrap();
    assert!(svg.contains("<svg"));
    assert!(svg.contains("BEAM Process Reductions"));
    assert!(svg.contains("MyApp.Orders.handle_call/3"));

    // capture.json must validate cleanly via CaptureRecord::read_from_path.
    let cap = hotlap::capture::CaptureRecord::read_from_path(&layout.capture_json()).unwrap();
    assert_eq!(cap.series.len(), 3);
    for (lane, unit, weight) in [
        ("beam_samples", "samples", 2),
        ("beam_reductions", "reductions", 4500),
    ] {
        let replay = hotlap::analysis::analyze_input(layout.root(), Some(lane)).unwrap();
        assert_eq!(replay.source.unit, unit);
        assert_eq!(replay.total_samples, weight);
    }
    assert_eq!(cap.platform, "unknown");
    assert_eq!(cap.exit_status, None);
    assert_eq!(
        cap.series[0]
            .observations
            .iter()
            .map(|o| o.value)
            .sum::<u64>(),
        4500
    );
}

#[test]
fn reductions_fold_by_process_across_counter_reset_without_endpoint_mfa() {
    let jsonl = concat!(
        r#"{"schema_version":1,"kind":"header","exec_incarnation":"inc","node":"n@h","os_pid":1}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","pid":"<0.1.0>","reductions":100,"current_function":"app:first/0","stack":["app:first/0"]}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","pid":"<0.1.0>","reductions":112,"current_function":"app:second/0","stack":["app:second/0"]}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","pid":"<0.1.0>","reductions":3,"current_function":"app:third/0","stack":["app:third/0"]}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","pid":"<0.1.0>","reductions":8,"current_function":"app:fourth/0","stack":["app:fourth/0"]}"#,
        "\n"
    );
    let report =
        analyze_beam_sidecar_reader(jsonl.as_bytes(), &[], SidecarLimits::default()).unwrap();
    assert_eq!(report.processes[0].reduction_delta, 17);
    assert_eq!(report.processes[0].reduction_counter_resets, 1);
    assert!(report.busy_folded.contains("beam_process:<0.1.0> 17"));
    assert!(!report.busy_folded.contains("app:"));
    let cap = report.to_capture_record("cap-no-footer", 1_700_000_000_000);
    assert_eq!(
        cap.series[0].coverage.status,
        hotlap::capture::CoverageStatus::Partial
    );
    assert_eq!(cap.series[0].coverage.dropped_records, None);
}

#[test]
fn negative_clock_and_missing_memory_do_not_invent_evidence() {
    let rows = concat!(
        r#"{"schema_version":1,"kind":"header","os_pid":7,"exec_incarnation":"vm","monotonic_ns":-100,"system_time_ns":1000000000}"#,
        "\n",
        r#"{"schema_version":1,"kind":"process_sample","pid":"<0.1.0>","exec_incarnation":"vm","monotonic_ns":-43,"reductions":1,"stack":["run:f/0"]}"#,
        "\n",
        r#"{"schema_version":1,"kind":"footer","os_pid":7,"exec_incarnation":"vm","monotonic_ns":-40,"system_time_ns":1000000060,"samples_emitted":1}"#,
        "\n"
    );
    let report =
        analyze_beam_sidecar_reader(rows.as_bytes(), &[], SidecarLimits::default()).unwrap();
    let capture = report.to_capture_record("vm", 88);
    capture.validate().unwrap();
    assert_eq!(capture.started_at_unix_ms, 1000);
    assert_eq!(capture.ended_at_unix_ms, Some(1000));
    assert!(
        capture
            .series
            .iter()
            .all(|s| s.id != "beam_vm_memory_bytes")
    );
    let window = &capture.series[0].window;
    assert_eq!(window.end_ns.unwrap() - window.start_ns.unwrap(), 60);
    assert!(report.text().contains("memory unavailable"));
    assert!(
        analyze_beam_sidecar_reader(rows.repeat(2).as_bytes(), &[], SidecarLimits::default())
            .is_err()
    );
}

#[test]
fn reset_intervals_are_skipped_and_missing_categories_stay_unknown() {
    let input = [(40,80),(46,84),(1,1),(4,10)].into_iter().map(|(count,words)|{
        format!(r#"{{"schema_version":1,"kind":"memory_snapshot","total":88,"gc_count":{count},"gc_words":{words},"carrier_bytes":20,"block_bytes":50}}"#)
    }).collect::<Vec<_>>().join("\n");
    let report =
        analyze_beam_sidecar_reader(input.as_bytes(), &[], SidecarLimits::default()).unwrap();
    assert_eq!(report.memory.gc_count_delta, 9);
    assert_eq!(report.memory.gc_words_delta, 13);
    assert_eq!(report.memory.gc_intervals, 2);
    assert_eq!(report.memory.gc_counter_resets, 1);
    assert!(report.memory.latest_binary_bytes.is_none());
    assert!(report.text().contains("Blocks exceed carrier capacity"));
}

#[test]
fn folded_stacks_preserve_distinct_quoted_mfas_and_code_versions() {
    let names = ["'a:b':c/1", "a:'b:c'/1", "a:c/1@v1", "a:c/1@v2"];
    let mut input = String::new();
    for name in names {
        let row = serde_json::json!({
            "schema_version": 1, "kind": "process_sample", "pid": "<0.1.0>",
            "stack": [name],
        });
        input.push_str(&row.to_string());
        input.push('\n');
    }
    let report =
        analyze_beam_sidecar_reader(input.as_bytes(), &[], SidecarLimits::default()).unwrap();
    for name in names {
        assert!(
            report.stacks_folded.contains(&format!(";{name} 1\n")),
            "{}",
            report.stacks_folded
        );
    }
}

#[test]
fn refc_binary_candidates_track_sharing_gc_churn_and_incomplete_coverage() {
    let entry = |id, pid| serde_json::json!({"id": id, "pid": pid, "bytes": 4096});
    let a = entry("a", "<0.1.0>");
    let shared = entry("a", "<0.2.0>");
    let b = entry("b", "<0.1.0>");
    let c = entry("c", "<0.1.0>");
    let snapshot = |total, gc, entries, skipped, truncated, omitted| {
        serde_json::json!({
            "schema_version": 1, "kind": "memory_snapshot", "total": total,
            "gc_count": gc, "gc_words": gc,
            "refc_binary_holders": {
                "entries": entries, "skipped_processes": skipped,
                "truncated_processes": truncated, "truncated_entries": omitted
            }
        })
    };
    let first = snapshot(10000, 1, vec![a.clone(), a.clone(), shared], 0, 0, 0);
    let report =
        analyze_beam_sidecar_reader(first.to_string().as_bytes(), &[], SidecarLimits::default())
            .unwrap();
    let evidence = report.memory.refc_binary_holders.as_ref().unwrap();
    assert_eq!(evidence.latest_binaries.len(), 1);
    assert_eq!(evidence.latest_binaries[0].holders.len(), 2);
    assert_eq!(evidence.latest_unique_bytes, 4096);
    assert_eq!(evidence.latest_holder_reference_bytes, 8192);
    assert_eq!(report.memory.latest_total_bytes, 10000);

    let input = [
        first,
        snapshot(12000, 1, vec![a, b], 0, 0, 0),
        snapshot(14000, 2, vec![c], 0, 0, 0),
        snapshot(16000, 2, vec![entry("d", "<0.3.0>")], 0, 0, 0),
        snapshot(18000, 3, vec![], 2, 1, 4),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let report =
        analyze_beam_sidecar_reader(input.as_bytes(), &[], SidecarLimits::default()).unwrap();
    let evidence = report.memory.refc_binary_holders.as_ref().unwrap();
    assert_eq!(evidence.snapshots, 5);
    assert_eq!(evidence.repeated_candidates, 1);
    assert_eq!(evidence.newly_observed_candidates, 3);
    assert_eq!(evidence.no_longer_observed_after_gc, 2);
    assert_eq!(evidence.no_longer_observed_without_gc, 1);
    assert_eq!(evidence.no_longer_observed_unknown, 1);
    assert_eq!(evidence.skipped_processes, 2);
    assert_eq!(evidence.truncated_processes, 1);
    assert_eq!(evidence.truncated_entries, 4);
    assert_eq!(report.memory.latest_total_bytes, 18000);
    assert_eq!(report.memory.peak_total_bytes, 18000);
    assert!(report.text().contains("absent after GC=2"));
    assert!(!report.text().to_lowercase().contains("leak"));
}

#[test]
fn sidecar_boundaries_and_unknown_fields() {
    let header = r#"{"schema_version":1,"kind":"header","exec_incarnation":"vm","os_pid":7,"monotonic_ns":1}"#;
    let row = r#"{"schema_version":1,"kind":"memory_snapshot","exec_incarnation":"vm","monotonic_ns":2,"total":100,"future_evidence":true}"#;
    let footer = r#"{"schema_version":1,"kind":"footer","exec_incarnation":"vm","os_pid":7,"monotonic_ns":3}"#;
    let parse =
        |input: &str| analyze_beam_sidecar_reader(input.as_bytes(), &[], SidecarLimits::default());
    let report = parse(&format!("{row}\n{footer}")).unwrap();
    assert!(!report.has_header);
    assert!(report.has_footer);
    assert_eq!(report.degraded_unknown_fields, ["future_evidence"]);
    assert!(report.memory.refc_binary_holders.is_none());
    let report = parse(&format!("{header}\n{row}")).unwrap();
    assert!(report.has_header);
    assert!(!report.has_footer);
    assert!(parse(&format!("{header}\n{header}")).is_err());
    let foreign = row.replace(r#""vm""#, r#""other-vm""#);
    assert!(parse(&format!("{header}\n{foreign}")).is_err());
    assert!(parse(&format!("{row}\n{foreign}")).is_err());
}
