use std::path::PathBuf;

use hotlap::cli::Cli;
use hotlap::process::RealCommandRunner;
use hotlap::run_parsed_cli_with_runner;

fn push_leb_u32(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = u8::try_from(value & 0x7f).expect("7-bit mask");
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb_u32(out, u32::try_from(payload.len()).expect("section len"));
    out.extend_from_slice(payload);
}

fn push_name(out: &mut Vec<u8>, value: &str) {
    push_leb_u32(out, u32::try_from(value.len()).expect("name len"));
    out.extend_from_slice(value.as_bytes());
}

fn build_named_wasm(module_name: &str, func_name: &str, build_id: Option<&[u8]>) -> Vec<u8> {
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    // Type section: 1 func () -> ()
    let mut types = Vec::new();
    push_leb_u32(&mut types, 1);
    types.extend_from_slice(&[0x60, 0, 0]);
    push_section(&mut out, 1, &types);

    // Function section: 1 defined func of type 0
    let mut funcs = Vec::new();
    push_leb_u32(&mut funcs, 1);
    push_leb_u32(&mut funcs, 0);
    push_section(&mut out, 3, &funcs);

    // Code section: 1 body with 0 locals + nop + nop + end
    let mut code = Vec::new();
    push_leb_u32(&mut code, 1);
    let body = [0x00, 0x01, 0x01, 0x0b];
    push_leb_u32(&mut code, u32::try_from(body.len()).expect("body len"));
    code.extend_from_slice(&body);
    push_section(&mut out, 10, &code);

    // `name` custom section
    let mut name_sec = Vec::new();
    push_name(&mut name_sec, "name");
    let mut mod_sub = Vec::new();
    push_name(&mut mod_sub, module_name);
    push_section(&mut name_sec, 0, &mod_sub);
    let mut fn_sub = Vec::new();
    push_leb_u32(&mut fn_sub, 1);
    push_leb_u32(&mut fn_sub, 0);
    push_name(&mut fn_sub, func_name);
    push_section(&mut name_sec, 1, &fn_sub);
    push_section(&mut out, 0, &name_sec);

    if let Some(id) = build_id {
        let mut build_sec = Vec::new();
        push_name(&mut build_sec, "build_id");
        build_sec.extend_from_slice(id);
        push_section(&mut out, 0, &build_sec);
    }

    out
}

fn run_cli(args: &[&str]) -> hotlap::CliOutput {
    let cli = Cli::parse_from(args);
    run_parsed_cli_with_runner(cli, &RealCommandRunner::default()).expect("CLI succeeds")
}

#[test]
fn plumbing_parse_wasm_summary_and_summarize_report_metadata() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wasm_path = dir.path().join("demo.wasm");
    std::fs::write(
        &wasm_path,
        build_named_wasm("demo_mod", "hot_compute", Some(b"\xde\xad\xbe\xef")),
    )
    .expect("write wasm");

    let path_str = wasm_path.to_str().expect("utf8 path");
    let json_out = run_cli(&[
        "hotlap", "plumbing", "parse", "wasm", "summary", "--json", path_str,
    ]);
    let value: serde_json::Value = serde_json::from_str(&json_out.stdout).expect("json");
    assert_eq!(value["module_name"], "demo_mod");
    assert_eq!(value["build_id"], "deadbeef");
    assert_eq!(value["defined_functions"], 1);
    assert_eq!(value["named_functions"], 1);
    assert_eq!(value["has_name_section"], true);
    assert_eq!(value["stripped"], true);

    let sum_out = run_cli(&["hotlap", "plumbing", "summarize", path_str]);
    assert!(sum_out.stdout.contains("wasm module:"));
    assert!(sum_out.stdout.contains("module name: demo_mod"));
    assert!(sum_out.stdout.contains("build id: deadbeef"));
}

#[test]
fn plumbing_parse_wasm_resolve_uses_name_section_and_source_map() {
    let dir = tempfile::tempdir().expect("tempdir");
    let wasm_path = dir.path().join("demo.wasm");
    std::fs::write(
        &wasm_path,
        build_named_wasm("demo_mod", "hot_compute", None),
    )
    .expect("write wasm");
    let map_path = dir.path().join("demo.wasm.map");
    std::fs::write(
        &map_path,
        r#"{"version":3,"sources":["src/lib.rs"],"names":["hot_compute"],"mappings":"EAAA"}"#,
    )
    .expect("write source map");

    let out = run_cli(&[
        "hotlap",
        "plumbing",
        "parse",
        "wasm",
        "resolve",
        "--source-map",
        map_path.to_str().expect("map path"),
        "--json",
        wasm_path.to_str().expect("wasm path"),
        "0x2",
    ]);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(value["frame"]["function"], "hot_compute");
    assert_eq!(value["status"]["has_source_map"], true);
    assert_eq!(value["frame"]["location"]["file"], "src/lib.rs");
}

#[test]
fn plumbing_parse_browser_profile_and_summarize_dispatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile_path = dir.path().join("app.cpuprofile");
    std::fs::write(
        &profile_path,
        r#"{
          "nodes": [
            {"id": 1, "callFrame": {"functionName": "main", "url": "app.js"}, "children": [2]},
            {"id": 2, "callFrame": {"functionName": "wasm-function[0]", "url": "wasm://wasm/deadbeef:0x2"}}
          ],
          "samples": [1, 2],
          "timeDeltas": [100, 400]
        }"#,
    )
    .expect("write cpuprofile");
    let out_dir = dir.path().join("out");
    let wasm_path = dir.path().join("deadbeef.wasm");
    std::fs::write(
        &wasm_path,
        build_named_wasm("deadbeef", "hot_compute", Some(b"\xde\xad\xbe\xef")),
    )
    .expect("write wasm");

    let out = run_cli(&[
        "hotlap",
        "plumbing",
        "parse",
        "browser-profile",
        "summary",
        "--wasm-debug",
        wasm_path.to_str().expect("wasm path"),
        "--out",
        out_dir.to_str().expect("out dir"),
        "--json",
        profile_path.to_str().expect("profile path"),
    ]);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(value["format"], "chrome_cpu_profile");
    assert_eq!(value["total_samples"], 2);
    assert!(out_dir.join("summary.json").is_file());
    assert!(out_dir.join("stacks.folded").is_file());

    let sum_out = run_cli(&[
        "hotlap",
        "plumbing",
        "summarize",
        "--json",
        profile_path.to_str().expect("profile path"),
    ]);
    let sum_value: serde_json::Value = serde_json::from_str(&sum_out.stdout).expect("sum json");
    assert_eq!(sum_value["format"], "chrome_cpu_profile");
}

#[test]
fn plumbing_parse_wasm_guest_supports_string_array_format() {
    let dir = tempfile::tempdir().expect("tempdir");
    let guest_path = dir.path().join("guest.json");
    std::fs::write(
        &guest_path,
        r#"{
          "meta": {"interval": 1.0, "preprocessedProfileVersion": 55, "product": "app.wasm"},
          "threads": [{
            "name": "main",
            "stringArray": ["_start", "hot_compute"],
            "funcTable": {"schema": {"name": 0}, "data": [[0], [1]]},
            "frameTable": {"schema": {"func": 0}, "data": [[0], [1]]},
            "stackTable": {"schema": {"prefix": 0, "frame": 1}, "data": [[null, 0], [0, 1]]},
            "samples": {"schema": {"stack": 0, "time": 1}, "data": [[1, 0.0], [1, 1.0]]}
          }]
        }"#,
    )
    .expect("write guest profile");
    let out_dir = dir.path().join("guest-out");

    let out = run_cli(&[
        "hotlap",
        "plumbing",
        "parse",
        "wasm-guest",
        "summary",
        "--out",
        out_dir.to_str().expect("out dir"),
        "--json",
        guest_path.to_str().expect("guest path"),
    ]);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).expect("json");
    assert_eq!(value["total_samples"], 2);
    assert_eq!(value["threads"], 1);
    assert!(out_dir.join("stacks.wasm.guest.folded").is_file());
    let folded = std::fs::read_to_string(out_dir.join("stacks.wasm.guest.folded")).expect("folded");
    assert!(folded.contains("hot_compute"));
}

#[test]
fn plumbing_fold_accepts_jit_flags() {
    let cli = Cli::parse_from([
        "hotlap",
        "plumbing",
        "fold",
        "--perf-map",
        "/tmp/perf-42.map",
        "--jitdump",
        "/tmp/jit-42.dump",
        "--jit-dir",
        "/tmp/jit",
        "perf.data",
    ]);
    match cli.command {
        hotlap::cli::CliCommand::Plumbing {
            command: hotlap::cli::PlumbingCommand::Fold(args),
        } => {
            assert_eq!(args.perf_maps, vec![PathBuf::from("/tmp/perf-42.map")]);
            assert_eq!(args.jitdumps, vec![PathBuf::from("/tmp/jit-42.dump")]);
            assert_eq!(args.jit_dir, Some(PathBuf::from("/tmp/jit")));
        }
        other => panic!("expected plumbing fold, got {other:?}"),
    }
}
