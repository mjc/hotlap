use std::path::Path;

use hotlap::backends::wasm_runtime::{
    WASM_GUEST_FOLDED_ARTIFACT, WASM_GUEST_UNIT, WasmDualLaneSummary, WasmGuestSource,
    WasmHostCpuSource, WasmHostCpuSummary, WasmHostOs, WasmRuntimeKind, WasmtimeLaunchInputs,
    detect_wasm_runtime, parse_wasmtime_guest_profile, plan_wasmtime_launch,
};

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn inputs<'a>(
    command: &'a [String],
    host_os: WasmHostOs,
    perf_available: bool,
    guest_profile_path: Option<&'a Path>,
) -> WasmtimeLaunchInputs<'a> {
    WasmtimeLaunchInputs {
        command,
        host_os,
        perf_available,
        guest_profile_path,
    }
}

#[test]
fn detects_wasmtime_run_and_serve() {
    let run = detect_wasm_runtime(&args(&["wasmtime", "run", "app.wasm"]));
    assert_eq!(run.kind, WasmRuntimeKind::Wasmtime);
    assert_eq!(run.subcommand.as_deref(), Some("run"));
    assert_eq!(run.modules, vec!["app.wasm"]);
    assert!(run.is_wasm());

    let serve = detect_wasm_runtime(&args(&["/usr/bin/wasmtime", "serve", "app.wasm"]));
    assert_eq!(serve.subcommand.as_deref(), Some("serve"));
    assert_eq!(serve.program.as_deref(), Some("/usr/bin/wasmtime"));
}

#[test]
fn detects_precompiled_flag_and_cwasm() {
    let flagged = detect_wasm_runtime(&args(&[
        "wasmtime",
        "run",
        "--allow-precompiled",
        "app.cwasm",
    ]));
    assert!(flagged.precompiled);
    assert_eq!(flagged.modules, vec!["app.cwasm"]);

    let bare = detect_wasm_runtime(&args(&["app.cwasm"]));
    assert!(bare.precompiled);
    assert!(bare.is_wasm());
    assert_eq!(bare.kind, WasmRuntimeKind::Unknown);
}

#[test]
fn detects_wasmer_and_wasmedge() {
    let wasmer = detect_wasm_runtime(&args(&["wasmer", "run", "app.wasm"]));
    assert_eq!(wasmer.kind, WasmRuntimeKind::Wasmer);

    let wasmedge = detect_wasm_runtime(&args(&["wasmedge", "app.wasm"]));
    assert_eq!(wasmedge.kind, WasmRuntimeKind::WasmEdge);
}

#[test]
fn detects_component_model_metadata() {
    let detection = detect_wasm_runtime(&args(&[
        "wasmtime",
        "run",
        "--wasm",
        "component-model=y",
        "app.wasm",
    ]));
    assert!(detection.component_model);

    let by_extension = detect_wasm_runtime(&args(&["wasmtime", "run", "app.component.wasm"]));
    assert!(by_extension.component_model);
}

#[test]
fn non_wasm_command_is_a_negative_control() {
    let detection = detect_wasm_runtime(&args(&["python3", "app.py"]));
    assert_eq!(detection.kind, WasmRuntimeKind::Unknown);
    assert_eq!(detection.modules, Vec::<String>::new());
    assert!(!detection.precompiled);
    assert!(!detection.is_wasm());
}

#[test]
fn bare_wasm_module_is_recognized_without_a_runtime() {
    let detection = detect_wasm_runtime(&args(&["app.wasm"]));
    assert_eq!(detection.kind, WasmRuntimeKind::Unknown);
    assert_eq!(detection.module_count(), 1);
    assert!(detection.is_wasm());
}

#[test]
fn planner_linux_injects_jitdump_when_perf_is_available() {
    let command = args(&["wasmtime", "run", "app.wasm"]);
    let plan = plan_wasmtime_launch(&inputs(&command, WasmHostOs::Linux, true, None));
    assert_eq!(
        plan.command,
        args(&["wasmtime", "run", "--profile=jitdump", "app.wasm"])
    );
    assert_eq!(plan.injected_profile.as_deref(), Some("jitdump"));
    assert!(plan.preserved_profile.is_none());
    assert_eq!(plan.host_cpu, WasmHostCpuSource::Perf);
    assert_eq!(plan.guest_wasm, WasmGuestSource::None);
    assert!(plan.injected());
}

#[test]
fn planner_linux_falls_back_to_guest_without_perf() {
    let command = args(&["wasmtime", "run", "app.wasm"]);
    let plan = plan_wasmtime_launch(&inputs(&command, WasmHostOs::Linux, false, None));
    assert_eq!(
        plan.command,
        args(&["wasmtime", "run", "--profile=guest", "app.wasm"])
    );
    assert_eq!(plan.host_cpu, WasmHostCpuSource::None);
    assert_eq!(plan.guest_wasm, WasmGuestSource::GuestProfiler);
}

#[test]
fn planner_macos_injects_guest_with_output_path() {
    let command = args(&["wasmtime", "run", "app.wasm"]);
    let path = Path::new("/tmp/wasmtime-guest.json");
    let plan = plan_wasmtime_launch(&inputs(&command, WasmHostOs::Macos, true, Some(path)));
    assert_eq!(
        plan.command,
        args(&[
            "wasmtime",
            "run",
            "--profile=guest,/tmp/wasmtime-guest.json",
            "app.wasm"
        ])
    );
    assert_eq!(plan.host_cpu, WasmHostCpuSource::Xctrace);
    assert_eq!(plan.guest_wasm, WasmGuestSource::GuestProfiler);
}

#[test]
fn planner_preserves_user_profile_equals_form() {
    let command = args(&["wasmtime", "run", "--profile=jitdump", "app.wasm"]);
    let plan = plan_wasmtime_launch(&inputs(&command, WasmHostOs::Linux, true, None));
    assert_eq!(plan.command, command);
    assert_eq!(plan.preserved_profile.as_deref(), Some("jitdump"));
    assert!(plan.injected_profile.is_none());
    assert_eq!(
        plan.command
            .iter()
            .filter(|arg| *arg == "--profile=jitdump")
            .count(),
        1
    );
}

#[test]
fn planner_preserves_user_profile_space_form() {
    let command = args(&["wasmtime", "--profile", "guest", "run", "app.wasm"]);
    let plan = plan_wasmtime_launch(&inputs(&command, WasmHostOs::Macos, true, None));
    assert_eq!(plan.command, command);
    assert_eq!(plan.preserved_profile.as_deref(), Some("guest"));
    assert!(plan.injected_profile.is_none());
    assert_eq!(plan.host_cpu, WasmHostCpuSource::Xctrace);
    assert_eq!(plan.guest_wasm, WasmGuestSource::GuestProfiler);
}

#[test]
fn planner_leaves_non_wasmtime_commands_unchanged() {
    let command = args(&["python3", "app.py"]);
    let plan = plan_wasmtime_launch(&inputs(&command, WasmHostOs::Linux, true, None));
    assert_eq!(plan.command, command);
    assert!(plan.injected_profile.is_none());
    assert_eq!(plan.runtime, WasmRuntimeKind::Unknown);
}

const GECKO_PROFILE: &str = r#"{
  "meta": { "interval": 1 },
  "threads": [
    {
      "name": "main",
      "samples": {
        "schema": { "stack": 0, "time": 1 },
        "data": [[3, 1.0], [3, 1.0], [0, 2.0], [99, 0.5]]
      },
      "frameTable": {
        "schema": ["func"],
        "data": [[0], [1], [2]]
      },
      "funcTable": {
        "schema": ["name", "resource", "component"],
        "data": [[0, null, null], [1, 2, null], [3, 2, 4]]
      },
      "stackTable": {
        "schema": ["frame", "prefix"],
        "data": [[0, 0], [1, 0], [2, 1], [1, 2]]
      },
      "stringTable": ["<unknown>", "parse", "guest.wasm", "run", "my-component"]
    }
  ]
}"#;

#[test]
fn parses_gecko_tables_into_folded_stacks_and_summary() {
    let profile = parse_wasmtime_guest_profile(GECKO_PROFILE).unwrap();
    assert_eq!(profile.folded_artifact_name(), WASM_GUEST_FOLDED_ARTIFACT);
    assert_eq!(
        profile.folded.lines().collect::<Vec<_>>(),
        vec![
            "guest_wasm;main;<unknown> 1",
            "guest_wasm;main;guest.wasm::parse;my-component::guest.wasm::run;guest.wasm::parse 2",
        ]
    );

    let summary = &profile.summary;
    assert_eq!(summary.unit, WASM_GUEST_UNIT);
    assert_eq!(summary.total_samples, 4);
    assert_eq!(summary.attributed_samples, 3);
    assert_eq!(summary.unattributed_samples, 1);
    assert_eq!(summary.threads, 1);
    assert_eq!(summary.distinct_stacks, 2);
    assert_eq!(summary.functions, 3);
    assert_eq!(summary.modules, vec!["guest.wasm", "my-component"]);
    assert!(summary.component_model);
    assert_eq!(summary.interval_us, Some(1000));
    assert_eq!(summary.sample_time_us, 4500);
}

#[test]
fn parses_chrome_style_top_level_samples() {
    let profile = parse_wasmtime_guest_profile(
        r#"{
          "meta": { "interval": 10 },
          "samples": [2, 2, 1],
          "frameTable": { "schema": ["func"], "data": [[0], [1]] },
          "funcTable": { "schema": ["name"], "data": [[0], [1]] },
          "stackTable": { "schema": ["frame", "prefix"], "data": [[0, 0], [1, 0], [1, 1]] },
          "stringTable": ["entry", "work"]
        }"#,
    )
    .unwrap();
    assert_eq!(
        profile.folded.lines().collect::<Vec<_>>(),
        vec!["guest_wasm;main;work 1", "guest_wasm;main;work;work 2"]
    );
    assert_eq!(profile.summary.total_samples, 3);
    assert_eq!(profile.summary.attributed_samples, 3);
    assert_eq!(profile.summary.unattributed_samples, 0);
    assert_eq!(profile.summary.interval_us, Some(10_000));
}

#[test]
fn parses_streaming_samples_object_and_keeps_unattributed_separate() {
    let profile = parse_wasmtime_guest_profile(
        r#"{
          "threads": [
            {
              "name": "worker",
              "samples": { "stack": [0, 0, 99], "time": [2, 2, 1], "length": 3 }
            }
          ],
          "frameTable": { "schema": ["func"], "data": [[0]] },
          "funcTable": { "schema": ["name"], "data": [[0]] },
          "stringTable": ["worker_fn"]
        }"#,
    )
    .unwrap();
    assert_eq!(
        profile.folded.lines().collect::<Vec<_>>(),
        vec!["guest_wasm;worker;worker_fn 2"]
    );
    assert_eq!(profile.summary.total_samples, 3);
    assert_eq!(profile.summary.attributed_samples, 2);
    assert_eq!(profile.summary.unattributed_samples, 1);
    assert_eq!(profile.summary.sample_time_us, 5000);
}

#[test]
fn rejects_invalid_or_non_object_json() {
    assert!(parse_wasmtime_guest_profile("{").is_err());
    assert!(parse_wasmtime_guest_profile("[]").is_err());
}

#[test]
fn dual_lane_summary_keeps_guest_and_host_denominators_separate() {
    let profile = parse_wasmtime_guest_profile(GECKO_PROFILE).unwrap();
    let summary = WasmDualLaneSummary {
        guest_wasm: Some(profile.summary),
        host_cpu: Some(WasmHostCpuSummary {
            source: "perf".to_owned(),
            unit: "nanoseconds",
            samples: 99,
            folded: None,
        }),
    };
    assert_eq!(summary.guest_samples(), Some(4));
    assert_eq!(summary.host_samples(), Some(99));
    assert_eq!(summary.lane_units(), (Some("samples"), Some("nanoseconds")));
    let json = serde_json::to_value(&summary).unwrap();
    assert_eq!(json["guest_wasm"]["total_samples"], 4);
    assert_eq!(json["host_cpu"]["samples"], 99);
    assert!(json.get("total").is_none());
}

#[test]
fn wasmtime_columnar_v55_profile_resolves_resource_table_and_root_stack() {
    let json = r#"{
      "meta": {"interval": 1.0, "preprocessedProfileVersion": 55},
      "threads": [{
        "name": "main",
        "stringArray": ["hostcall", "app.wasm", "_start", "hot_fn"],
        "resourceTable": {"length": 1, "name": [1]},
        "funcTable": {"length": 2, "name": [2, 3], "resource": [0, 0]},
        "frameTable": {"length": 2, "func": [0, 1]},
        "stackTable": {"length": 2, "prefix": [null, 0], "frame": [0, 1]},
        "samples": {"length": 1, "stack": [1], "time": [0.0]}
      }]
    }"#;
    let profile = parse_wasmtime_guest_profile(json).expect("v55 profile parses");
    assert_eq!(profile.summary.total_samples, 1);
    assert_eq!(profile.summary.attributed_samples, 1);
    assert_eq!(profile.summary.modules, vec!["app.wasm"]);
    assert!(
        profile
            .folded
            .contains("app.wasm::_start;app.wasm::hot_fn 1")
    );
    assert!(!profile.folded.contains("hostcall"));
}
