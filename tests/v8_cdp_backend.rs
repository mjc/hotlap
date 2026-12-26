use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use hotlap::backends::v8_cdp::{
    ARDIA_DEFAULT_PROGRAM, AllocationSampleSummary, ArdiaCaptureKind, ArdiaCaptureOptions,
    ArdiaCommand, ArdiaPerfTraceOptions, AutoAttachConfig, BrowserVersion, CdpCommand,
    CdpCorrelator, CdpError, CdpMessage, CdpRequest, ChromiumLaunchOptions, CpuProfileSummary,
    DevToolsTarget, EndpointProbe, InspectorEndpoint, InspectorGap, JsWasmRuntimeKind,
    LaunchOptions, NodeLaunchOptions, TargetCategory, TargetInventory, TracingConfig,
    TracingTransferMode, WsFrame, WsMessageAssembler, WsOpcode, find_program_in_path, http_get,
    parse_ws_handshake_response, plan_ardia_capture, plan_ardia_launch, plan_chromium_launch,
    plan_deno_launch, plan_launch, plan_node_launch, probe_runtime, ws_handshake_request,
};
use serde_json::{Value, json};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

// ---------------------------------------------------------------------------
// Runtime detection
// ---------------------------------------------------------------------------

#[test]
fn detects_runtimes_from_programs_and_flags() {
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["node", "app.js"])),
        JsWasmRuntimeKind::Node
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["/usr/local/bin/deno", "run"])),
        JsWasmRuntimeKind::Deno
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["bun", "run"])),
        JsWasmRuntimeKind::Bun
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["ardia", "browse", "profiler", "start"])),
        JsWasmRuntimeKind::Ardia
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["chromium", "--headless"])),
        JsWasmRuntimeKind::Chromium
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["mystery", "--inspect=9229", "app.js"])),
        JsWasmRuntimeKind::Node
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["mystery", "--remote-debugging-port=0"])),
        JsWasmRuntimeKind::Chromium
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&[
            "mystery",
            "ws://127.0.0.1:9222/devtools/page/1"
        ])),
        JsWasmRuntimeKind::Chromium
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["mystery", "http://localhost:9222/json/list"])),
        JsWasmRuntimeKind::Chromium
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_command(&args(&["mystery"])),
        JsWasmRuntimeKind::Unknown
    );
}

#[test]
fn detects_urls_without_guessing_file_urls() {
    assert_eq!(
        JsWasmRuntimeKind::detect_url("ws://127.0.0.1:9229/uuid"),
        Some(JsWasmRuntimeKind::Chromium)
    );
    assert_eq!(
        JsWasmRuntimeKind::detect_url("http://localhost:9222/json/version"),
        Some(JsWasmRuntimeKind::Chromium)
    );
    assert_eq!(JsWasmRuntimeKind::detect_url("file:///tmp/app.js"), None);
    assert!(JsWasmRuntimeKind::Ardia.exposes_v8_inspector());
    assert!(!JsWasmRuntimeKind::Unknown.exposes_v8_inspector());
}

// ---------------------------------------------------------------------------
// Launch planning
// ---------------------------------------------------------------------------

#[test]
fn node_planner_preserves_user_inspector_flags() {
    let explicit = plan_node_launch(
        &args(&["node", "--inspect=9229", "app.js"]),
        &NodeLaunchOptions::default(),
    );
    assert_eq!(explicit.args, args(&["--inspect=9229", "app.js"]));
    assert_eq!(explicit.injected_args, Vec::<String>::new());
    assert_eq!(
        explicit.endpoint,
        InspectorEndpoint::Existing("127.0.0.1:9229".to_string())
    );

    let break_flag = plan_node_launch(
        &args(&["node", "--inspect-brk", "app.js"]),
        &NodeLaunchOptions::default(),
    );
    assert_eq!(break_flag.args, args(&["--inspect-brk", "app.js"]));
    assert_eq!(
        break_flag.endpoint,
        InspectorEndpoint::Existing(format!(
            "127.0.0.1:{}",
            hotlap::backends::v8_cdp::DEFAULT_NODE_INSPECTOR_PORT
        ))
    );

    let port_flag = plan_node_launch(
        &args(&["node", "--inspect-port", "9300", "app.js"]),
        &NodeLaunchOptions::default(),
    );
    assert_eq!(
        port_flag.endpoint,
        InspectorEndpoint::Existing("127.0.0.1:9300".to_string())
    );
}

#[test]
fn node_planner_injects_an_ephemeral_loopback_inspector() {
    let plan = plan_node_launch(&args(&["node", "app.js"]), &NodeLaunchOptions::default());
    assert_eq!(plan.injected_args, args(&["--inspect=127.0.0.1:0"]));
    assert_eq!(plan.args, args(&["--inspect=127.0.0.1:0", "app.js"]));
    assert_eq!(plan.endpoint, InspectorEndpoint::LoopbackEphemeral);
    assert_eq!(
        plan.command(),
        args(&["node", "--inspect=127.0.0.1:0", "app.js"])
    );
}

#[test]
fn node_planner_inserts_after_a_wrapper_runtime_token() {
    let plan = plan_node_launch(
        &args(&["env", "MODE=test", "node", "app.js"]),
        &NodeLaunchOptions::default(),
    );
    assert_eq!(
        plan.command(),
        args(&[
            "env",
            "MODE=test",
            "node",
            "--inspect=127.0.0.1:0",
            "app.js"
        ])
    );
}

#[test]
fn node_planner_pairs_linux_perf_flags() {
    let options = NodeLaunchOptions {
        perf_prof: true,
        perf_prof_unwinding_info: true,
        target_os: Some("linux".to_string()),
    };
    let plan = plan_node_launch(&args(&["node", "app.js"]), &options);
    assert_eq!(
        plan.injected_args,
        args(&[
            "--inspect=127.0.0.1:0",
            "--perf-prof",
            "--perf-prof-unwinding-info"
        ])
    );

    let unwinding_only = NodeLaunchOptions {
        perf_prof: false,
        perf_prof_unwinding_info: true,
        target_os: Some("linux".to_string()),
    };
    let plan = plan_node_launch(&args(&["node", "app.js"]), &unwinding_only);
    assert!(plan.injected_args.contains(&"--perf-prof".to_string()));
    assert!(
        plan.injected_args
            .contains(&"--perf-prof-unwinding-info".to_string())
    );

    let existing_perf = plan_node_launch(&args(&["node", "--perf-prof", "app.js"]), &options);
    assert_eq!(
        existing_perf.injected_args,
        args(&["--inspect=127.0.0.1:0", "--perf-prof-unwinding-info"])
    );
}

#[test]
fn node_planner_skips_perf_outside_linux() {
    let options = NodeLaunchOptions {
        perf_prof: true,
        perf_prof_unwinding_info: true,
        target_os: Some("macos".to_string()),
    };
    let plan = plan_node_launch(&args(&["node", "app.js"]), &options);
    assert_eq!(plan.injected_args, args(&["--inspect=127.0.0.1:0"]));
    assert!(
        plan.diagnostics
            .iter()
            .any(|line| line.contains("only supported on Linux"))
    );
}

#[test]
fn node_planner_leaves_unpaired_user_unwinding_flag_alone() {
    let plan = plan_node_launch(
        &args(&["node", "--perf-prof-unwinding-info", "app.js"]),
        &NodeLaunchOptions::default(),
    );
    assert!(!plan.injected_args.contains(&"--perf-prof".to_string()));
    assert!(
        plan.diagnostics
            .iter()
            .any(|line| line.contains("without --perf-prof"))
    );
}

#[test]
fn deno_planner_only_adds_a_missing_inspector() {
    let plan = plan_deno_launch(&args(&["deno", "run", "main.ts"]));
    assert_eq!(
        plan.args,
        args(&["--inspect=127.0.0.1:0", "run", "main.ts"])
    );
    assert_eq!(plan.runtime, JsWasmRuntimeKind::Deno);

    let explicit = plan_deno_launch(&args(&["deno", "--inspect=1234", "run"]));
    assert_eq!(explicit.injected_args, Vec::<String>::new());
    assert_eq!(
        explicit.endpoint,
        InspectorEndpoint::Existing("127.0.0.1:1234".to_string())
    );
}

#[test]
fn ardia_planner_never_injects_browser_flags() {
    let plan = plan_ardia_launch(&args(&["ardia", "browse", "profiler", "start"]));
    assert_eq!(plan.injected_args, Vec::<String>::new());
    assert_eq!(plan.args, args(&["browse", "profiler", "start"]));
    assert_eq!(plan.endpoint, InspectorEndpoint::NotConfigured);
    assert_ne!(plan.diagnostics, Vec::<String>::new());

    let explicit = plan_ardia_launch(&args(&[
        "ardia",
        "browse",
        "cdp",
        "--cdp-url=ws://127.0.0.1:9222/devtools/browser/abc",
    ]));
    assert_eq!(
        explicit.endpoint,
        InspectorEndpoint::Existing("ws://127.0.0.1:9222/devtools/browser/abc".to_string())
    );
    assert_eq!(explicit.diagnostics, Vec::<String>::new());
    assert!(
        !explicit
            .args
            .iter()
            .any(|arg| arg.starts_with("--remote-debugging-port"))
    );
}

#[test]
fn chromium_planner_adds_managed_flags_only_when_missing() {
    let options = ChromiumLaunchOptions {
        headless: true,
        user_data_dir: Some("/tmp/hotlap-profile".into()),
    };
    let plan = plan_chromium_launch(&args(&["chromium"]), &options);
    assert_eq!(
        plan.injected_args,
        args(&[
            "--remote-debugging-port=0",
            "--user-data-dir=/tmp/hotlap-profile",
            "--headless=new"
        ])
    );
    assert_eq!(plan.endpoint, InspectorEndpoint::LoopbackEphemeral);

    let explicit = plan_chromium_launch(
        &args(&[
            "chromium",
            "--remote-debugging-port=9333",
            "--user-data-dir=/custom",
            "--headless",
        ]),
        &options,
    );
    assert_eq!(explicit.injected_args, Vec::<String>::new());
    assert_eq!(
        explicit.endpoint,
        InspectorEndpoint::Existing("http://127.0.0.1:9333".to_string())
    );

    let pipe = plan_chromium_launch(&args(&["chromium", "--remote-debugging-pipe"]), &options);
    assert_eq!(pipe.endpoint, InspectorEndpoint::Pipe);

    let zero = plan_chromium_launch(&args(&["chromium", "--remote-debugging-port=0"]), &options);
    assert_eq!(zero.endpoint, InspectorEndpoint::LoopbackEphemeral);
}

#[test]
fn launch_dispatcher_selects_the_detected_runtime() {
    let plan = plan_launch(&args(&["deno", "run"]), &LaunchOptions::default());
    assert_eq!(plan.runtime, JsWasmRuntimeKind::Deno);

    let plan = plan_launch(&args(&["mystery"]), &LaunchOptions::default());
    assert_eq!(plan.runtime, JsWasmRuntimeKind::Unknown);
    assert_ne!(plan.diagnostics, Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// Ardia command builders
// ---------------------------------------------------------------------------

#[test]
fn ardia_cdp_commands_carry_params_targets_and_sessions() {
    assert_eq!(
        ArdiaCommand::cdp("Profiler.enable").args,
        args(&["browse", "cdp", "Profiler.enable"])
    );
    let with_params =
        ArdiaCommand::cdp_with_params("Runtime.evaluate", &json!({"expression": "1+1"}));
    assert_eq!(
        with_params.args,
        args(&[
            "browse",
            "cdp",
            "Runtime.evaluate",
            "{\"expression\":\"1+1\"}"
        ])
    );
    let decorated = ArdiaCommand::cdp("Profiler.start")
        .with_target("browser")
        .with_session("session-1")
        .with_param("samplingInterval", "100")
        .with_json_param("options", &json!({"a": 1}));
    assert_eq!(
        decorated.args,
        args(&[
            "browse",
            "cdp",
            "Profiler.start",
            "--target",
            "browser",
            "--cdp-session",
            "session-1",
            "--param",
            "samplingInterval=100",
            "--param",
            "options:={\"a\":1}"
        ])
    );
    assert_eq!(
        ArdiaCommand::cdp_events().args,
        args(&["browse", "cdp", "events"])
    );
    assert_eq!(
        ArdiaCommand::cdp_wait().args,
        args(&["browse", "cdp", "wait"])
    );
    assert_eq!(
        ArdiaCommand::cdp_session().args,
        args(&["browse", "cdp", "session"])
    );
    assert_eq!(
        ArdiaCommand::cdp_reset().args,
        args(&["browse", "cdp", "reset"])
    );
}

#[test]
fn ardia_profiler_trace_perf_and_tab_commands() {
    assert_eq!(
        ArdiaCommand::profiler_start(&args(&["v8", "node"])).args,
        args(&["browse", "profiler", "start", "--categories", "v8,node"])
    );
    assert_eq!(
        ArdiaCommand::profiler_stop(Some(std::path::Path::new("/tmp/cpu.cpuprofile"))).args,
        args(&["browse", "profiler", "stop", "/tmp/cpu.cpuprofile"])
    );
    assert_eq!(
        ArdiaCommand::trace_start(&args(&["devtools.timeline"])).args,
        args(&[
            "browse",
            "trace",
            "start",
            "--categories",
            "devtools.timeline"
        ])
    );
    assert_eq!(
        ArdiaCommand::trace_stop(None).args,
        args(&["browse", "trace", "stop"])
    );

    let perf = ArdiaCommand::perf_trace(&ArdiaPerfTraceOptions {
        duration: Some("5s".to_string()),
        reload: true,
        out: Some("/tmp/perf.json".into()),
    });
    assert_eq!(
        perf.args,
        args(&[
            "browse",
            "perf",
            "trace",
            "--duration",
            "5s",
            "--reload",
            "--out",
            "/tmp/perf.json"
        ])
    );

    assert_eq!(ArdiaCommand::tabs_usage().args, args(&["tabs", "--usage"]));
    assert_eq!(
        ArdiaCommand::tabs_pid(42).args,
        args(&["tabs", "--pid", "42"])
    );
    assert_eq!(
        ArdiaCommand::tabs_usage().command("/Users/mjc/.local/bin/ardia"),
        args(&["/Users/mjc/.local/bin/ardia", "tabs", "--usage"])
    );
}

#[test]
fn ardia_capture_plan_sequences_start_and_stop() {
    let options = ArdiaCaptureOptions {
        program: ARDIA_DEFAULT_PROGRAM.to_string(),
        categories: args(&["v8"]),
        output_path: Some("/tmp/cpu.cpuprofile".into()),
        duration: None,
        reload: false,
    };
    let plan = plan_ardia_capture(ArdiaCaptureKind::CpuProfile, &options);
    assert_eq!(
        plan.command_lines(),
        vec![
            args(&["ardia", "browse", "profiler", "start", "--categories", "v8"]),
            args(&["ardia", "browse", "profiler", "stop", "/tmp/cpu.cpuprofile"]),
        ]
    );

    let perf_options = ArdiaCaptureOptions {
        output_path: Some("/tmp/perf.json".into()),
        duration: Some("2s".to_string()),
        reload: true,
        ..ArdiaCaptureOptions::default()
    };
    let plan = plan_ardia_capture(ArdiaCaptureKind::PerfTrace, &perf_options);
    assert_eq!(
        plan.command_lines(),
        vec![args(&[
            "ardia",
            "browse",
            "perf",
            "trace",
            "--duration",
            "2s",
            "--reload",
            "--out",
            "/tmp/perf.json"
        ])]
    );
}

// ---------------------------------------------------------------------------
// Target discovery
// ---------------------------------------------------------------------------

fn sample_targets_json() -> &'static str {
    r#"[
      {"id":"page-1","type":"page","title":"App","url":"http://localhost:3000/","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/page-1","attached":false},
      {"id":"worker-1","type":"worker","title":"Worker","url":"http://localhost:3000/worker.js","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/worker-1"},
      {"id":"shared-1","type":"shared_worker","title":"Shared","url":"http://localhost:3000/shared.js"},
      {"id":"sw-1","type":"service_worker","title":"SW","url":"http://localhost:3000/sw.js","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/sw-1"},
      {"id":"node-1","type":"node","title":"node","url":"file:///app.js","webSocketDebuggerUrl":"ws://127.0.0.1:9229/uuid"},
      {"id":"browser-1","type":"browser","title":"Browser","url":""}
    ]"#
}

fn sample_version_json() -> &'static str {
    r#"{"Browser":"Ardia/1.0","Protocol-Version":"1.3","User-Agent":"Mozilla/5.0","V8-Version":"12.0","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/x"}"#
}

#[test]
fn json_list_splits_pages_workers_service_workers_and_node() {
    let inventory = TargetInventory::from_json_list(sample_targets_json()).unwrap();
    assert_eq!(inventory.targets.len(), 6);
    assert_eq!(inventory.pages().len(), 1);
    assert_eq!(inventory.workers().len(), 2);
    assert_eq!(inventory.service_workers().len(), 1);
    assert_eq!(inventory.node_targets().len(), 1);
    assert_eq!(inventory.by_category(TargetCategory::Other).len(), 1);
    assert_eq!(inventory.attachable(true).len(), 4);
    assert_eq!(inventory.attachable(false).len(), 2);

    let worker = inventory
        .workers()
        .into_iter()
        .find(|target| target.target_type == "worker")
        .unwrap();
    assert_eq!(worker.category(), TargetCategory::Worker);
    assert!(worker.is_attachable());
    let shared = inventory
        .targets
        .iter()
        .find(|target| target.id == "shared-1")
        .unwrap();
    assert!(!shared.is_attachable());
    assert_eq!(TargetCategory::ServiceWorker.as_str(), "service_worker");
    assert_eq!(TargetCategory::Node.as_str(), "node");
}

#[test]
fn json_version_parses_optional_metadata() {
    let version = BrowserVersion::from_json(sample_version_json()).unwrap();
    assert_eq!(version.browser, "Ardia/1.0");
    assert_eq!(version.protocol_version.as_deref(), Some("1.3"));
    assert_eq!(version.v8_version.as_deref(), Some("12.0"));
    assert_eq!(
        version.websocket_debugger_url.as_deref(),
        Some("ws://127.0.0.1:9222/devtools/browser/x")
    );
    let minimal = BrowserVersion::from_json("{}").unwrap();
    assert_eq!(minimal, BrowserVersion::default());
}

#[test]
fn json_list_rejects_non_array_payloads() {
    let error = TargetInventory::from_json_list("{\"targets\":[]}").unwrap_err();
    assert!(matches!(error, CdpError::Protocol(_)));
    let error = TargetInventory::from_json_list("not json").unwrap_err();
    assert!(matches!(error, CdpError::Json(_)));
}

// ---------------------------------------------------------------------------
// WebSocket framing
// ---------------------------------------------------------------------------

#[test]
fn ws_masked_encoding_matches_the_rfc_example() {
    let frame = WsFrame::text("Hello");
    let encoded = frame.encode_with_mask_key([0x37, 0xFA, 0x21, 0x3D]);
    assert_eq!(
        encoded,
        vec![
            0x81, 0x85, 0x37, 0xFA, 0x21, 0x3D, 0x7F, 0x9F, 0x4D, 0x51, 0x58
        ]
    );
    let (decoded, consumed) = WsFrame::decode(&encoded).unwrap().unwrap();
    assert_eq!(decoded, frame);
    assert_eq!(consumed, encoded.len());
}

#[test]
fn ws_round_trips_small_unmasked_text() {
    let frame = WsFrame::text("hello");
    let encoded = frame.encode(false);
    assert_eq!(encoded, b"\x81\x05hello".to_vec());
    let (decoded, consumed) = WsFrame::decode(&encoded).unwrap().unwrap();
    assert_eq!(decoded, frame);
    assert_eq!(decoded.text_payload().unwrap(), "hello");
    assert_eq!(consumed, encoded.len());
}

#[test]
fn ws_uses_16_bit_length_for_medium_payloads() {
    let payload = vec![b'a'; 300];
    let frame = WsFrame::text(payload.clone());
    let encoded = frame.encode(true);
    assert_eq!(encoded[1] & 0x7F, 126);
    let (decoded, consumed) = WsFrame::decode(&encoded).unwrap().unwrap();
    assert_eq!(decoded.payload, payload);
    assert_eq!(consumed, encoded.len());
}

#[test]
fn ws_uses_64_bit_length_for_large_payloads() {
    let payload = vec![b'b'; 70_000];
    let frame = WsFrame::binary(payload.clone());
    let encoded = frame.encode(true);
    assert_eq!(encoded[1] & 0x7F, 127);
    let (decoded, consumed) = WsFrame::decode(&encoded).unwrap().unwrap();
    assert_eq!(decoded.opcode, WsOpcode::Binary);
    assert_eq!(decoded.payload, payload);
    assert_eq!(consumed, encoded.len());
}

#[test]
fn ws_control_frames_round_trip() {
    for frame in [
        WsFrame::ping("p"),
        WsFrame::pong("q"),
        WsFrame::close(Some(1000), "bye"),
    ] {
        let encoded = frame.encode(true);
        let (decoded, _) = WsFrame::decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded, frame);
    }
    let close = WsFrame::close(Some(1000), "bye");
    assert_eq!(&close.payload[..2], &1000_u16.to_be_bytes());
}

#[test]
fn ws_incomplete_frames_wait_for_more_bytes() {
    let encoded = WsFrame::text("hello").encode(true);
    assert_eq!(
        WsFrame::decode(&encoded[..encoded.len() - 1]).unwrap(),
        None
    );
    assert_eq!(WsFrame::decode(&encoded[..1]).unwrap(), None);
    let (frames, consumed) = WsFrame::decode_all(&encoded[..encoded.len() - 1]).unwrap();
    assert_eq!(frames, []);
    assert_eq!(consumed, 0);
}

#[test]
fn ws_decode_all_returns_complete_frames_and_leaves_the_tail() {
    let mut buffer = WsFrame::text("one").encode(true);
    buffer.extend(WsFrame::text("two").encode(false));
    let partial = WsFrame::text("three").encode(false);
    buffer.extend(&partial[..partial.len() - 1]);
    let (frames, consumed) = WsFrame::decode_all(&buffer).unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].text_payload().unwrap(), "one");
    assert_eq!(frames[1].text_payload().unwrap(), "two");
    assert_eq!(consumed, buffer.len() - (partial.len() - 1));
}

#[test]
fn ws_rejects_malformed_frames() {
    let mut reserved = WsFrame::text("x").encode(false);
    reserved[0] |= 0x40;
    assert!(matches!(
        WsFrame::decode(&reserved).unwrap_err(),
        CdpError::Protocol(_)
    ));

    let mut unknown = WsFrame::text("x").encode(false);
    unknown[0] = (unknown[0] & 0xF0) | 0x3;
    assert!(matches!(
        WsFrame::decode(&unknown).unwrap_err(),
        CdpError::Protocol(_)
    ));

    let fragmented_control = WsFrame {
        fin: false,
        opcode: WsOpcode::Ping,
        payload: Vec::new(),
    };
    assert!(matches!(
        WsFrame::decode(&fragmented_control.encode(false)).unwrap_err(),
        CdpError::Protocol(_)
    ));

    let oversized_control = WsFrame {
        fin: true,
        opcode: WsOpcode::Ping,
        payload: vec![0; 126],
    };
    assert!(matches!(
        WsFrame::decode(&oversized_control.encode(false)).unwrap_err(),
        CdpError::Protocol(_)
    ));

    let binary = WsFrame::binary("x");
    assert!(matches!(
        binary.text_payload().unwrap_err(),
        CdpError::Protocol(_)
    ));
}

#[test]
fn ws_message_assembler_reassembles_fragments() {
    let mut assembler = WsMessageAssembler::new();
    assert_eq!(
        assembler
            .push(WsFrame {
                fin: false,
                opcode: WsOpcode::Text,
                payload: b"Hel".to_vec(),
            })
            .unwrap(),
        None
    );
    assert_eq!(
        assembler
            .push(WsFrame {
                fin: false,
                opcode: WsOpcode::Continuation,
                payload: b"lo ".to_vec(),
            })
            .unwrap(),
        None
    );
    let message = assembler
        .push(WsFrame {
            fin: true,
            opcode: WsOpcode::Continuation,
            payload: b"world".to_vec(),
        })
        .unwrap()
        .unwrap();
    assert_eq!(message.opcode, WsOpcode::Text);
    assert_eq!(message.text_payload().unwrap(), "Hello world");

    let ping = assembler.push(WsFrame::ping("p")).unwrap().unwrap();
    assert_eq!(ping.opcode, WsOpcode::Ping);
    assert!(assembler.push(WsFrame::text("x")).unwrap().is_some());
}

#[test]
fn ws_handshake_helpers_check_the_upgrade() {
    let request = ws_handshake_request("127.0.0.1:9229", "/uuid", "dGhlIHNhbXBsZSBub25jZQ==");
    assert!(request.starts_with("GET /uuid HTTP/1.1\r\n"));
    assert!(request.contains("Host: 127.0.0.1:9229\r\n"));
    assert!(request.contains("Sec-WebSocket-Version: 13\r\n"));

    parse_ws_handshake_response(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: abc\r\n\r\n",
    )
    .unwrap();
    assert!(
        parse_ws_handshake_response(
            "HTTP/1.1 400 Bad Request\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: abc\r\n\r\n"
        )
        .is_err()
    );
    assert!(
        parse_ws_handshake_response(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// CDP JSON-RPC
// ---------------------------------------------------------------------------

#[test]
fn cdp_request_serializes_with_and_without_params() {
    assert_eq!(
        CdpRequest::new(7, "Profiler.enable").to_json(),
        "{\"id\":7,\"method\":\"Profiler.enable\"}"
    );
    assert_eq!(
        CdpRequest::new(8, "Runtime.evaluate")
            .with_params(json!({"expression": "1+1"}))
            .to_json(),
        "{\"id\":8,\"method\":\"Runtime.evaluate\",\"params\":{\"expression\":\"1+1\"}}"
    );
    assert_eq!(
        CdpRequest::new(9, "Tracing.end")
            .to_frame()
            .text_payload()
            .unwrap(),
        "{\"id\":9,\"method\":\"Tracing.end\"}"
    );
}

#[test]
fn cdp_messages_parse_responses_errors_and_events() {
    let response = CdpMessage::parse("{\"id\":1,\"result\":{\"profile\":{}}}").unwrap();
    match response {
        CdpMessage::Response(response) => {
            assert_eq!(response.id, 1);
            assert_eq!(response.into_result().unwrap(), json!({"profile": {}}));
        }
        other @ CdpMessage::Event(_) => panic!("expected response, got {other:?}"),
    }

    let error = CdpMessage::parse(
        "{\"id\":2,\"error\":{\"code\":-32601,\"message\":\"not found\",\"data\":\"Profiler.nope\"}}",
    )
    .unwrap();
    match error {
        CdpMessage::Response(response) => {
            let error = response.into_result().unwrap_err();
            assert!(error.to_string().contains("-32601"));
            assert!(error.to_string().contains("Profiler.nope"));
        }
        other @ CdpMessage::Event(_) => panic!("expected response, got {other:?}"),
    }

    let event =
        CdpMessage::parse("{\"method\":\"Tracing.dataCollected\",\"params\":{\"value\":[]}}")
            .unwrap();
    match event {
        CdpMessage::Event(event) => {
            assert_eq!(event.method, "Tracing.dataCollected");
            assert_eq!(event.params, Some(json!({"value": []})));
        }
        other @ CdpMessage::Response(_) => panic!("expected event, got {other:?}"),
    }

    assert!(matches!(
        CdpMessage::parse("{\"neither\":true}").unwrap_err(),
        CdpError::Protocol(_)
    ));
}

#[test]
fn cdp_correlator_matches_request_ids() {
    let mut correlator = CdpCorrelator::new();
    let first = correlator.issue(&CdpCommand::profiler_enable());
    let second = correlator.issue(&CdpCommand::profiler_start());
    assert_eq!(first.id, 1);
    assert_eq!(second.id, 2);
    assert_eq!(correlator.pending_len(), 2);

    let second_response = CdpMessage::parse("{\"id\":2,\"result\":{}}").unwrap();
    let resolved = correlator.resolve(&second_response).unwrap();
    assert_eq!(resolved.method, "Profiler.start");
    assert_eq!(correlator.pending_len(), 1);

    let unknown = CdpMessage::parse("{\"id\":99,\"result\":{}}").unwrap();
    assert!(correlator.resolve(&unknown).is_none());
    let event = CdpMessage::parse("{\"method\":\"Profiler.done\"}").unwrap();
    assert!(correlator.resolve(&event).is_none());
}

#[test]
fn cdp_command_payloads_cover_profiler_heap_target_and_tracing() {
    assert_eq!(CdpCommand::profiler_enable().method, "Profiler.enable");
    assert_eq!(CdpCommand::profiler_start().method, "Profiler.start");
    assert_eq!(CdpCommand::profiler_stop().method, "Profiler.stop");
    assert_eq!(CdpCommand::runtime_enable().method, "Runtime.enable");

    let heap = CdpCommand::heap_profiler_start_sampling(Some(4096));
    assert_eq!(heap.method, "HeapProfiler.startSampling");
    assert_eq!(heap.params, Some(json!({"samplingInterval": 4096})));
    assert_eq!(CdpCommand::heap_profiler_start_sampling(None).params, None);
    assert_eq!(
        CdpCommand::heap_profiler_stop_sampling().method,
        "HeapProfiler.stopSampling"
    );

    let attach = CdpCommand::target_set_auto_attach(AutoAttachConfig::default());
    assert_eq!(attach.method, "Target.setAutoAttach");
    assert_eq!(
        attach.params,
        Some(json!({
            "autoAttach": true,
            "waitForDebuggerOnStart": false,
            "flatten": true,
        }))
    );

    let tracing = TracingConfig {
        categories: vec!["devtools.timeline".to_string()],
        excluded_categories: vec!["v8".to_string()],
        transfer_mode: TracingTransferMode::ReturnAsStream,
        trace_buffer_size_kib: Some(1024),
    };
    let start = CdpCommand::tracing_start(&tracing);
    assert_eq!(start.method, "Tracing.start");
    assert_eq!(
        start.params,
        Some(json!({
            "traceConfig": {
                "includedCategories": ["devtools.timeline"],
                "excludedCategories": ["v8"],
                "traceBufferSizeInKb": 1024,
            },
            "transferMode": "ReturnAsStream",
        }))
    );
    assert_eq!(CdpCommand::tracing_end().method, "Tracing.end");
}

// ---------------------------------------------------------------------------
// Profile payloads
// ---------------------------------------------------------------------------

#[test]
fn cpu_profile_summary_aggregates_samples() {
    let stop = json!({
        "profile": {
            "nodes": [
                {"id": 1, "callFrame": {"functionName": "(root)", "url": "", "lineNumber": -1, "columnNumber": -1}, "hitCount": 0},
                {"id": 2, "callFrame": {"functionName": "hot", "url": "file:///app.js", "lineNumber": 3, "columnNumber": 5}, "hitCount": 1},
                {"id": 3, "callFrame": {"functionName": "wasm-function[7]", "url": "wasm://wasm/abc", "lineNumber": 0, "columnNumber": 0}, "hitCount": 1}
            ],
            "startTime": 1000.0,
            "endTime": 2500.0,
            "samples": [2, 2, 3],
            "timeDeltas": [10, 20, 30]
        }
    });
    let summary = CpuProfileSummary::from_profiler_stop(&stop).unwrap();
    assert_eq!(summary.node_count, 3);
    assert_eq!(summary.sample_count, 3);
    assert_eq!(summary.duration_us, 1500.0);
    assert_eq!(summary.total_hits, 3);
    assert_eq!(summary.wasm_hit_count(), 1);
    let top = summary.top_functions(1);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].function_name, "hot");
    assert_eq!(top[0].hit_count, 2);
    assert!(!top[0].is_wasm);

    assert!(CpuProfileSummary::from_profiler_stop(&json!({})).is_err());
}

#[test]
fn cpu_profile_without_samples_uses_hit_counts() {
    let profile = json!({
        "nodes": [
            {"id": 1, "callFrame": {"functionName": "a", "url": "file:///a.js"}, "hitCount": 4}
        ],
        "startTime": 0.0,
        "endTime": 10.0
    });
    let summary = CpuProfileSummary::from_profile(&profile).unwrap();
    assert_eq!(summary.sample_count, 0);
    assert_eq!(summary.total_hits, 4);
}

#[test]
fn allocation_sampling_summary_attributes_wasm_frames() {
    let stop = json!({
        "profile": {
            "head": {
                "callFrame": {"functionName": "(root)", "url": "", "lineNumber": -1, "columnNumber": -1},
                "selfSize": 0,
                "id": 1,
                "children": [
                    {
                        "callFrame": {"functionName": "allocA", "url": "file:///a.js", "lineNumber": 1, "columnNumber": 2},
                        "selfSize": 100,
                        "id": 2,
                        "children": [
                            {
                                "callFrame": {"functionName": "wasm-function[3]", "url": "wasm://wasm/xyz", "lineNumber": 0, "columnNumber": 0},
                                "selfSize": 50,
                                "id": 3,
                                "children": []
                            }
                        ]
                    },
                    {
                        "callFrame": {"functionName": "allocA", "url": "file:///a.js", "lineNumber": 1, "columnNumber": 2},
                        "selfSize": 25,
                        "id": 4,
                        "children": []
                    }
                ]
            }
        }
    });
    let summary = AllocationSampleSummary::from_stop_sampling(&stop).unwrap();
    assert_eq!(summary.total_bytes, 175);
    assert_eq!(summary.node_count, 4);
    assert_eq!(summary.wasm_bytes, 50);
    assert_eq!(summary.wasm_frames().len(), 1);
    let alloc = summary
        .frames
        .iter()
        .find(|frame| frame.function_name == "allocA")
        .unwrap();
    assert_eq!(alloc.self_bytes, 125);
    assert_eq!(alloc.node_count, 2);
    assert!(!alloc.is_wasm);
    assert_eq!(summary.frames[0].function_name, "allocA");

    assert!(AllocationSampleSummary::from_stop_sampling(&json!({})).is_err());
}

// ---------------------------------------------------------------------------
// HTTP discovery
// ---------------------------------------------------------------------------

fn http_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn serve_http(responses: Vec<String>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let handle = std::thread::spawn(move || {
        let mut responses: VecDeque<String> = responses.into();
        while let Some(response) = responses.front().cloned() {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                // A reachability probe connected and closed without a request.
                continue;
            }
            responses.pop_front();
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (address, handle)
}

#[test]
fn http_get_reads_content_length_bodies() {
    let (address, server) = serve_http(vec![http_response("200 OK", "{\"ok\":true}")]);
    let response = http_get(&address, "/json/version", Duration::from_secs(2)).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.reason, "OK");
    assert_eq!(response.header("content-type"), Some("application/json"));
    assert_eq!(response.body_text().unwrap(), "{\"ok\":true}");
    server.join().unwrap();
}

#[test]
fn http_get_decodes_chunked_bodies() {
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
    let (address, server) = serve_http(vec![chunked.to_string()]);
    let response = http_get(&address, "/json/list", Duration::from_secs(2)).unwrap();
    assert_eq!(response.body_text().unwrap(), "hello world");
    server.join().unwrap();
}

#[test]
fn http_get_reports_truncated_bodies() {
    let truncated =
        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_string();
    let (address, server) = serve_http(vec![truncated]);
    let error = http_get(&address, "/json/list", Duration::from_secs(2)).unwrap_err();
    assert!(matches!(error, CdpError::Protocol(_)));
    server.join().unwrap();
}

#[test]
fn fetch_targets_maps_http_status_to_an_error() {
    let (address, server) = serve_http(vec![http_response("404 Not Found", "nope")]);
    let error =
        hotlap::backends::v8_cdp::fetch_targets(&address, Duration::from_secs(2)).unwrap_err();
    assert!(matches!(error, CdpError::Http { status: 404, .. }));
    server.join().unwrap();
}

#[test]
fn discover_targets_collects_targets_and_version() {
    let (address, server) = serve_http(vec![
        http_response("200 OK", sample_targets_json()),
        http_response("200 OK", sample_version_json()),
    ]);
    let inventory =
        hotlap::backends::v8_cdp::discover_targets(&address, Duration::from_secs(2)).unwrap();
    assert_eq!(inventory.targets.len(), 6);
    assert_eq!(
        inventory
            .version
            .as_ref()
            .map(|version| version.browser.as_str()),
        Some("Ardia/1.0")
    );
    assert_eq!(inventory.diagnostics, Vec::<String>::new());
    server.join().unwrap();
}

#[test]
fn discover_targets_records_a_failed_version_request() {
    let (address, server) = serve_http(vec![
        http_response("200 OK", sample_targets_json()),
        http_response("500 Internal Server Error", "boom"),
    ]);
    let inventory =
        hotlap::backends::v8_cdp::discover_targets(&address, Duration::from_secs(2)).unwrap();
    assert!(inventory.version.is_none());
    assert_eq!(inventory.diagnostics.len(), 1);
    assert!(inventory.diagnostics[0].contains("/json/version"));
    server.join().unwrap();
}

// ---------------------------------------------------------------------------
// Probes and diagnostics
// ---------------------------------------------------------------------------

#[test]
fn probe_reports_a_missing_runtime() {
    let probe = probe_runtime(
        JsWasmRuntimeKind::Node,
        Some("definitely-not-a-real-runtime-xyz"),
        None,
        Duration::from_millis(200),
    );
    assert!(!probe.is_available());
    assert_eq!(
        probe.gaps,
        vec![InspectorGap::RuntimeUnavailable {
            runtime: JsWasmRuntimeKind::Node,
            program: "definitely-not-a-real-runtime-xyz".to_string(),
        }]
    );
    assert_eq!(probe.program.as_ref().unwrap().path, None);
    assert!(probe.diagnostics()[0].contains("not installed"));
}

#[test]
fn probe_reports_an_unreachable_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    let probe = probe_runtime(
        JsWasmRuntimeKind::Ardia,
        None,
        Some(&address),
        Duration::from_millis(300),
    );
    assert!(!probe.is_available());
    assert!(matches!(probe.endpoint, EndpointProbe::Unreachable { .. }));
    assert!(matches!(
        probe.gaps.as_slice(),
        [InspectorGap::EndpointUnreachable { .. }]
    ));
}

#[test]
fn probe_reports_missing_input() {
    let probe = probe_runtime(
        JsWasmRuntimeKind::Unknown,
        None,
        None,
        Duration::from_millis(50),
    );
    assert_eq!(probe.gaps, vec![InspectorGap::NoProbeInput]);
    assert_eq!(probe.endpoint, EndpointProbe::NotProvided);
}

#[test]
fn probe_discovers_mock_targets() {
    let (address, server) = serve_http(vec![
        http_response("200 OK", sample_targets_json()),
        http_response("200 OK", sample_version_json()),
    ]);
    let probe = probe_runtime(
        JsWasmRuntimeKind::Chromium,
        None,
        Some(&address),
        Duration::from_secs(2),
    );
    assert!(probe.is_available(), "{:?}", probe.gaps);
    assert_eq!(
        probe.endpoint,
        EndpointProbe::Reachable {
            address: address.clone()
        }
    );
    let targets = probe.targets.unwrap();
    assert_eq!(targets.attachable(true).len(), 4);
    server.join().unwrap();
}

#[test]
fn probe_reports_http_and_malformed_responses() {
    let (address, server) = serve_http(vec![http_response("403 Forbidden", "no")]);
    let probe = probe_runtime(
        JsWasmRuntimeKind::Chromium,
        None,
        Some(&address),
        Duration::from_secs(2),
    );
    assert!(matches!(
        probe.gaps.as_slice(),
        [InspectorGap::HttpStatus { status: 403, .. }]
    ));
    server.join().unwrap();

    let (address, server) = serve_http(vec![http_response("200 OK", "not json")]);
    let probe = probe_runtime(
        JsWasmRuntimeKind::Chromium,
        None,
        Some(&address),
        Duration::from_secs(2),
    );
    assert!(matches!(
        probe.gaps.as_slice(),
        [InspectorGap::MalformedResponse { .. }]
    ));
    server.join().unwrap();
}

#[test]
fn probe_reports_no_attachable_targets() {
    let no_ws = r#"[{"id":"page","type":"page","title":"App","url":"http://localhost/"}]"#;
    let (address, server) = serve_http(vec![
        http_response("200 OK", no_ws),
        http_response("200 OK", "{}"),
    ]);
    let probe = probe_runtime(
        JsWasmRuntimeKind::Ardia,
        None,
        Some(&address),
        Duration::from_secs(2),
    );
    assert!(matches!(
        probe.gaps.as_slice(),
        [InspectorGap::NoAttachableTargets { .. }]
    ));
    server.join().unwrap();
}

#[test]
fn gap_messages_name_the_problem() {
    let gaps = [
        InspectorGap::InspectorRefused {
            detail: "Profiler.stop failed".to_string(),
        },
        InspectorGap::MissingWebSocketUrl {
            target_id: "page-1".to_string(),
        },
        InspectorGap::MalformedResponse {
            address: "127.0.0.1:9229".to_string(),
            detail: "bad json".to_string(),
        },
    ];
    assert!(gaps[0].message().contains("refused"));
    assert!(gaps[1].message().contains("page-1"));
    assert!(gaps[2].message().contains("127.0.0.1:9229"));
}

#[cfg(unix)]
#[test]
fn find_program_in_path_resolves_executables() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "hotlap-v8-cdp-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let program = root.join("ardia");
    std::fs::write(&program, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

    let found = find_program_in_path("ardia", Some(root.as_os_str()));
    assert_eq!(found, Some(program.clone()));
    assert_eq!(
        find_program_in_path("missing", Some(root.as_os_str())),
        None
    );
    assert_eq!(find_program_in_path("ardia", None), None);

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn target_struct_exposes_its_category() {
    let target = DevToolsTarget {
        id: "1".to_string(),
        target_type: "service_worker".to_string(),
        title: "sw".to_string(),
        url: "http://localhost/sw.js".to_string(),
        websocket_url: None,
        attached: false,
    };
    assert_eq!(target.category(), TargetCategory::ServiceWorker);
    assert!(!target.is_attachable());
}

// ---------------------------------------------------------------------------
// Optional live Node.js smoke test
// ---------------------------------------------------------------------------

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cdp_round_trip(
    stream: &mut std::net::TcpStream,
    buffer: &mut Vec<u8>,
    request: &CdpRequest,
) -> Value {
    stream
        .write_all(&request.to_frame().encode(true))
        .expect("send CDP request");
    loop {
        let (frames, consumed) = WsFrame::decode_all(buffer).expect("decode frames");
        if consumed > 0 {
            for frame in frames {
                if frame.opcode != WsOpcode::Text {
                    continue;
                }
                let message = CdpMessage::parse(frame.text_payload().expect("text payload"))
                    .expect("parse CDP message");
                if let CdpMessage::Response(response) = message
                    && response.id == request.id
                {
                    return response.into_result().expect("CDP response result");
                }
            }
            buffer.drain(..consumed);
        }
        let mut chunk = [0_u8; 8192];
        let read = stream.read(&mut chunk).expect("read from inspector");
        assert!(read > 0, "inspector closed before responding");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

#[test]
#[ignore = "starts a live Node.js inspector; run with node installed"]
fn live_node_inspector_cpu_profile_round_trip() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    if hotlap::backends::v8_cdp::find_program("node").is_none() {
        eprintln!("skipping live Node.js test: node is not on PATH");
        return;
    }

    let mut child = Command::new("node")
        .args([
            "--inspect=127.0.0.1:0",
            "--eval",
            "setInterval(() => { let x = 0; for (let i = 0; i < 200000; i++) x += i; }, 10);",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn node");
    let stderr = child.stderr.take().expect("node stderr");
    let _guard = ChildGuard(child);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    let ws_url = loop {
        let line = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("node did not print an inspector URL");
        if let Some(rest) = line.split("Debugger listening on ").nth(1) {
            break rest.trim().to_string();
        }
    };
    let without_scheme = ws_url.strip_prefix("ws://").expect("ws URL");
    let address = without_scheme
        .split_once('/')
        .map_or(without_scheme, |(address, _)| address)
        .to_string();

    let inventory = hotlap::backends::v8_cdp::discover_targets(&address, Duration::from_secs(5))
        .expect("discover node targets");
    assert!(
        !inventory.attachable(true).is_empty(),
        "no attachable Node targets: {inventory:?}"
    );
    let target = inventory.attachable(true)[0];
    let ws_target = target.websocket_url.as_deref().expect("target ws URL");
    let path = ws_target
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map_or("/".to_string(), |(_, path)| format!("/{path}"));

    let mut stream = std::net::TcpStream::connect(&address).expect("connect inspector");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .write_all(ws_handshake_request(&address, &path, "dGhlIHNhbXBsZSBub25jZQ==").as_bytes())
        .expect("send handshake");
    let mut handshake = Vec::new();
    loop {
        if let Some(index) = handshake
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            let tail = handshake.split_off(index + 4);
            parse_ws_handshake_response(std::str::from_utf8(&handshake).expect("ASCII headers"))
                .expect("handshake accepted");
            handshake = tail;
            break;
        }
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk).expect("read handshake");
        assert!(read > 0, "inspector closed during handshake");
        handshake.extend_from_slice(&chunk[..read]);
    }

    let mut buffer = handshake;
    let mut correlator = CdpCorrelator::new();
    let enable = correlator.issue(&CdpCommand::profiler_enable());
    cdp_round_trip(&mut stream, &mut buffer, &enable);
    let start = correlator.issue(&CdpCommand::profiler_start());
    cdp_round_trip(&mut stream, &mut buffer, &start);
    std::thread::sleep(Duration::from_millis(250));
    let stop = correlator.issue(&CdpCommand::profiler_stop());
    let result = cdp_round_trip(&mut stream, &mut buffer, &stop);

    let summary = CpuProfileSummary::from_profiler_stop(&result).expect("CPU profile summary");
    assert!(summary.node_count > 0, "empty CPU profile");
    assert!(summary.duration_us > 0.0, "zero-length CPU profile");
}

#[test]
fn probe_inspector_accepts_websocket_url_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let handle = std::thread::spawn(move || {
        let _ = listener.accept();
    });
    let ws_url = format!("ws://{addr}/devtools/browser/test-id");
    let probe = hotlap::backends::v8_cdp::probe_runtime(
        JsWasmRuntimeKind::Ardia,
        None,
        Some(&ws_url),
        Duration::from_secs(2),
    );
    handle.join().expect("listener join");
    assert!(
        matches!(probe.endpoint, EndpointProbe::Reachable { .. }),
        "expected reachable ws:// probe, got {:?}",
        probe.endpoint
    );
    assert!(probe.gaps.is_empty(), "unexpected gaps: {:?}", probe.gaps);
}
