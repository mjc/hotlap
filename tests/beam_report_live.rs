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
    assert!(
        report
            .stacks_folded
            .contains("beam_process:orders;gen_server:loop/7;MyApp.Orders.handle_call/3")
    );
    assert!(report.text().contains("reds+=4500"));
    assert!(report.text().contains("separate from native heap"));

    let dir = tempfile::tempdir().unwrap();
    let layout = write_beam_artifacts(&report, dir.path(), "cap-test", 1_700_000_000_000).unwrap();
    assert!(layout.stacks_folded().is_file());
    assert!(layout.stacks_tasks_busy_folded().is_file());
    assert!(layout.stacks_tasks_scheduled_folded().is_file());
    assert!(layout.summary_txt().is_file());
    assert!(layout.summary_json().is_file());
    assert!(layout.capture_json().is_file());
    let svg = std::fs::read_to_string(layout.flamegraph_svg()).unwrap();
    assert!(svg.contains("<svg"));
    assert!(svg.contains("Reductions Delta"));
    assert!(svg.contains("Mailbox Queue Gauge"));
    assert!(svg.contains("MyApp.Orders.handle_call/3"));

    // capture.json must validate cleanly via CaptureRecord::read_from_path.
    let cap = hotlap::capture::CaptureRecord::read_from_path(&layout.capture_json()).unwrap();
    assert_eq!(cap.series.len(), 2);
}
