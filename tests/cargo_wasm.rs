use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clap::Parser;
use hotlap::cargo_cli::{
    CargoCli, CargoCommand, CargoHotlapCommand, WasmRunnerSource, is_wasi_target, is_wasm_target,
    load_cargo_config, parse_cargo_config, resolve_wasm_runner, scan_wasm_sections,
    split_runner_command, wasm_runner_env_key, wasm_section_warnings, wasm_target_triple,
    wasm_workload,
};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};

// ---------------------------------------------------------------------------
// Triple detection
// ---------------------------------------------------------------------------

#[test]
fn detects_wasm32_and_wasm64_targets() {
    for triple in [
        "wasm32-wasip1",
        "wasm32-wasip2",
        "wasm32-unknown-unknown",
        "wasm64-wasip1",
        "wasm64-unknown-unknown",
    ] {
        assert!(is_wasm_target(triple), "{triple} should be a wasm target");
    }
    for triple in ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "wasm"] {
        assert!(
            !is_wasm_target(triple),
            "{triple} should not be a wasm target"
        );
    }
}

#[test]
fn distinguishes_wasi_from_bare_wasm_targets() {
    assert!(is_wasi_target("wasm32-wasip1"));
    assert!(is_wasi_target("wasm32-wasip2"));
    assert!(is_wasi_target("wasm64-wasip1"));
    assert!(!is_wasi_target("wasm32-unknown-unknown"));
    assert!(!is_wasi_target("x86_64-unknown-linux-gnu"));
}

#[test]
fn cli_target_overrides_config_target() {
    assert_eq!(
        wasm_target_triple(Some("wasm32-wasip2"), Some("x86_64-unknown-linux-gnu")),
        Some("wasm32-wasip2".to_string())
    );
    assert_eq!(
        wasm_target_triple(Some("x86_64-unknown-linux-gnu"), Some("wasm32-wasip1")),
        None
    );
    assert_eq!(
        wasm_target_triple(None, Some("wasm64-wasip1")),
        Some("wasm64-wasip1".to_string())
    );
    assert_eq!(wasm_target_triple(None, None), None);
}

#[test]
fn builds_cargo_target_runner_env_keys() {
    assert_eq!(
        wasm_runner_env_key("wasm32-wasip1"),
        "CARGO_TARGET_WASM32_WASIP1_RUNNER"
    );
    assert_eq!(
        wasm_runner_env_key("wasm64-unknown-unknown"),
        "CARGO_TARGET_WASM64_UNKNOWN_UNKNOWN_RUNNER"
    );
}

// ---------------------------------------------------------------------------
// Runner precedence and diagnostics
// ---------------------------------------------------------------------------

fn no_path_lookup(_name: &str) -> Option<PathBuf> {
    None
}

#[test]
fn environment_runner_beats_config_and_auto_detection() {
    let runner = resolve_wasm_runner(
        "wasm32-wasip1",
        |key| (key == "CARGO_TARGET_WASM32_WASIP1_RUNNER").then(|| "env-runner --flag".to_string()),
        Some("config-runner"),
        |name| (name == "wasmtime").then(|| PathBuf::from("/usr/bin/wasmtime")),
    )
    .expect("environment runner");

    assert_eq!(runner.tokens, ["env-runner", "--flag"]);
    assert_eq!(runner.source, WasmRunnerSource::Environment);
}

#[test]
fn config_runner_beats_auto_detection() {
    let runner = resolve_wasm_runner(
        "wasm32-wasip1",
        |_key| None,
        Some("config-runner --dir ."),
        |name| (name == "wasmtime").then(|| PathBuf::from("/usr/bin/wasmtime")),
    )
    .expect("config runner");

    assert_eq!(runner.tokens, ["config-runner", "--dir", "."]);
    assert_eq!(runner.source, WasmRunnerSource::CargoConfig);
}

#[test]
fn auto_detects_wasmtime_before_wasmer_for_wasi_targets() {
    let runner = resolve_wasm_runner(
        "wasm32-wasip1",
        |_key| None,
        None,
        |name| match name {
            "wasmtime" => Some(PathBuf::from("/usr/bin/wasmtime")),
            "wasmer" => Some(PathBuf::from("/usr/bin/wasmer")),
            _ => None,
        },
    )
    .expect("auto-detected wasmtime");

    assert_eq!(runner.tokens, ["wasmtime"]);
    assert_eq!(runner.source, WasmRunnerSource::AutoDetected);
}

#[test]
fn falls_back_to_wasmer_when_wasmtime_is_missing() {
    let runner = resolve_wasm_runner(
        "wasm32-wasip1",
        |_key| None,
        None,
        |name| (name == "wasmer").then(|| PathBuf::from("/usr/bin/wasmer")),
    )
    .expect("auto-detected wasmer");

    assert_eq!(runner.tokens, ["wasmer"]);
}

#[test]
fn missing_wasi_runner_lists_checked_keys_and_runtimes() {
    let error = resolve_wasm_runner("wasm32-wasip1", |_key| None, None, no_path_lookup)
        .expect_err("missing WASI runner");

    assert!(
        error.contains("CARGO_TARGET_WASM32_WASIP1_RUNNER"),
        "{error}"
    );
    assert!(error.contains("[target.wasm32-wasip1] runner"), "{error}");
    assert!(error.contains("wasmtime"), "{error}");
    assert!(error.contains("wasmer"), "{error}");
}

#[test]
fn unknown_unknown_without_runner_explains_browser_and_node_options() {
    let error = resolve_wasm_runner("wasm32-unknown-unknown", |_key| None, None, no_path_lookup)
        .expect_err("missing unknown-unknown runner");

    assert!(
        error.contains("CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER"),
        "{error}"
    );
    assert!(error.contains("browser"), "{error}");
    assert!(error.contains("Node"), "{error}");
    assert!(error.contains(".cpuprofile"), "{error}");
    assert!(error.contains("CDP"), "{error}");
}

// ---------------------------------------------------------------------------
// Command construction
// ---------------------------------------------------------------------------

fn tokens(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn wasmtime_gets_the_run_subcommand() {
    assert_eq!(
        wasm_workload(&tokens(&["wasmtime"]), "app.wasm", &[]),
        tokens(&["wasmtime", "run", "app.wasm"])
    );
}

#[test]
fn existing_wasmtime_run_subcommand_is_not_duplicated() {
    assert_eq!(
        wasm_workload(&tokens(&["wasmtime", "run"]), "app.wasm", &[]),
        tokens(&["wasmtime", "run", "app.wasm"])
    );
}

#[test]
fn wasmtime_runner_flags_are_preserved() {
    assert_eq!(
        wasm_workload(&tokens(&["wasmtime", "--dir", ".", "run"]), "app.wasm", &[]),
        tokens(&["wasmtime", "--dir", ".", "run", "app.wasm"])
    );
}

#[test]
fn forwards_user_arguments_after_the_wasm_artifact() {
    assert_eq!(
        wasm_workload(
            &tokens(&["wasmtime"]),
            "app.wasm",
            &tokens(&["--greet", "hello"])
        ),
        tokens(&["wasmtime", "run", "app.wasm", "--greet", "hello"])
    );
}

#[test]
fn does_not_append_the_wasm_artifact_twice() {
    assert_eq!(
        wasm_workload(&tokens(&["wasmtime", "run", "app.wasm"]), "app.wasm", &[]),
        tokens(&["wasmtime", "run", "app.wasm"])
    );
}

#[test]
fn splits_quoted_runner_commands() {
    assert_eq!(
        split_runner_command(r#"wasmtime --dir "some dir" --env 'A=B' run"#),
        tokens(&["wasmtime", "--dir", "some dir", "--env", "A=B", "run"])
    );
}

// ---------------------------------------------------------------------------
// Cargo configuration
// ---------------------------------------------------------------------------

#[test]
fn parses_build_target_and_target_runner() {
    let config = parse_cargo_config(
        r#"
[build]
target = "wasm32-wasip1"

[target.wasm32-wasip1]
runner = "wasmtime"
"#,
    );

    assert_eq!(config.build_target(), Some("wasm32-wasip1"));
    assert_eq!(config.runner("wasm32-wasip1"), Some("wasmtime"));
}

#[test]
fn parses_array_runners_and_quoted_target_headers() {
    let config = parse_cargo_config(
        r#"
[target.'wasm64-wasip1']
runner = ["wasmtime", "run", "--dir", "."]
"#,
    );

    assert_eq!(config.runner("wasm64-wasip1"), Some("wasmtime run --dir ."));
}

#[test]
fn ignores_comments_unrelated_sections_and_cfg_targets() {
    let config = parse_cargo_config(
        r#"
# a comment
[build]
target = "wasm32-wasip1" # inline comment
rustflags = ["-C", "target-feature=+simd128"]

[target.'cfg(unix)']
runner = "unix-runner"

[target.wasm32-unknown-unknown]
runner = "node" # browser-ish
"#,
    );

    assert_eq!(config.build_target(), Some("wasm32-wasip1"));
    assert_eq!(config.runner("cfg(unix)"), None);
    assert_eq!(config.runner("wasm32-unknown-unknown"), Some("node"));
}

#[test]
fn loads_configuration_from_dot_cargo_config() {
    let root = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(root.path().join(".cargo")).expect(".cargo");
    std::fs::write(
        root.path().join(".cargo/config"),
        "[build]\ntarget = \"wasm32-wasip2\"\n",
    )
    .expect("config");

    let config = load_cargo_config(root.path());

    assert_eq!(config.build_target(), Some("wasm32-wasip2"));
}

// ---------------------------------------------------------------------------
// .wasm section scanning
// ---------------------------------------------------------------------------

fn uleb128(mut value: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let byte = u8::try_from(value & 0x7f).expect("seven bits");
        value >>= 7;
        if value == 0 {
            bytes.push(byte);
            return bytes;
        }
        bytes.push(byte | 0x80);
    }
}

fn wasm_with_custom_sections(names: &[&str]) -> Vec<u8> {
    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
    for name in names {
        let mut payload = uleb128(u32::try_from(name.len()).expect("name length"));
        payload.extend_from_slice(name.as_bytes());
        bytes.push(0);
        bytes.extend(uleb128(
            u32::try_from(payload.len()).expect("payload length"),
        ));
        bytes.extend(payload);
    }
    bytes
}

#[test]
fn scans_name_and_debug_custom_sections() {
    let sections = scan_wasm_sections(&wasm_with_custom_sections(&[
        "name",
        ".debug_info",
        ".debug_line",
        "producers",
    ]))
    .expect("valid wasm");

    assert!(sections.has_name);
    assert_eq!(sections.debug_sections, [".debug_info", ".debug_line"]);
}

#[test]
fn ignores_non_custom_sections() {
    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
    // A type section (id 1) with an opaque three-byte payload.
    bytes.extend([1, 3, 0xaa, 0xbb, 0xcc]);

    let sections = scan_wasm_sections(&bytes).expect("valid section framing");

    assert!(!sections.has_name);
    assert_eq!(sections.debug_sections, Vec::<String>::new());
}

#[test]
fn rejects_non_wasm_and_truncated_modules() {
    assert!(scan_wasm_sections(b"not wasm").is_err());
    assert!(scan_wasm_sections(b"\0asm\x01\0\0\0\x00\x05\x03abc").is_err());
    assert!(scan_wasm_sections(b"\0asm\x01\0\0\0\x00").is_err());
}

#[test]
fn warns_for_stripped_modules_but_not_dev_builds() {
    let sections =
        scan_wasm_sections(&wasm_with_custom_sections(&["producers"])).expect("valid wasm");

    let warnings = wasm_section_warnings(&sections, false);

    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("name"), "{warnings:?}");
    assert!(warnings[1].contains(".debug_"), "{warnings:?}");
    assert_eq!(wasm_section_warnings(&sections, true), Vec::<String>::new());
}

#[test]
fn named_modules_with_debug_sections_have_no_warnings() {
    let sections = scan_wasm_sections(&wasm_with_custom_sections(&["name", ".debug_info"]))
        .expect("valid wasm");

    assert_eq!(
        wasm_section_warnings(&sections, false),
        Vec::<String>::new()
    );
}

// ---------------------------------------------------------------------------
// End-to-end Cargo CLI planning
// ---------------------------------------------------------------------------

struct RecordingRunner {
    commands: Mutex<Vec<CommandSpec>>,
    stdout: Vec<u8>,
}

impl RecordingRunner {
    fn new(stdout: Vec<u8>) -> Self {
        Self {
            commands: Mutex::new(Vec::new()),
            stdout,
        }
    }

    fn commands(&self) -> Vec<CommandSpec> {
        self.commands.lock().expect("commands lock").clone()
    }
}

impl CommandRunner for RecordingRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.commands
            .lock()
            .expect("commands lock")
            .push(command.clone());
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: self.stdout.clone(),
            stderr: Vec::new(),
        })
    }
}

fn write_package(root: &Path) {
    std::fs::create_dir_all(root.join("src")).expect("src");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("Cargo.toml");
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
}

fn cargo_artifact_messages(manifest_path: &Path, executable: &Path) -> Vec<u8> {
    let manifest_parent = manifest_path.parent().expect("manifest parent");
    let src_path = manifest_parent.join("src/main.rs");
    format!(
        concat!(
            r#"{{"reason":"compiler-artifact","package_id":"path+file://{}#demo@0.1.0","#,
            r#""manifest_path":"{}","target":{{"kind":["bin"],"crate_types":["bin"],"#,
            r#""name":"demo","src_path":"{}","edition":"2024","doc":true,"#,
            r#""doctest":false,"test":true}},"profile":{{"opt_level":"3","debuginfo":2,"#,
            r#""debug_assertions":false,"overflow_checks":false,"test":false}},"#,
            r#""features":[],"filenames":["{}"],"executable":"{}","fresh":false}}"#,
            "\n",
            r#"{{"reason":"build-finished","success":true}}"#,
            "\n",
        ),
        manifest_parent.display(),
        manifest_path.display(),
        src_path.display(),
        executable.display(),
        executable.display(),
    )
    .into_bytes()
}

#[test]
fn plans_wasm_workload_with_config_runner_and_sidecar() {
    let root = tempfile::tempdir().expect("tempdir");
    let package = root.path().join("package");
    write_package(&package);
    let manifest_path = package.join("Cargo.toml");
    std::fs::create_dir_all(package.join(".cargo")).expect(".cargo");
    std::fs::write(
        package.join(".cargo/config.toml"),
        "[target.wasm64-wasip1]\nrunner = \"wasmtime --dir .\"\n",
    )
    .expect("config");
    let wasm = package.join("target/wasm64-wasip1/release/demo.wasm");
    std::fs::create_dir_all(wasm.parent().expect("wasm parent")).expect("wasm dir");
    std::fs::write(&wasm, wasm_with_custom_sections(&["name", ".debug_info"]))
        .expect("wasm artifact");
    let sidecar = package.join("demo.debug.wasm");
    std::fs::write(&sidecar, wasm_with_custom_sections(&["name"])).expect("sidecar");
    let runner = RecordingRunner::new(cargo_artifact_messages(&manifest_path, &wasm));

    let cli = CargoCli::parse_from(hotlap::cargo_cli::normalize_cargo_args([
        "cargo-hotlap",
        "cpu",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest"),
        "--target",
        "wasm64-wasip1",
        "--wasm-debug",
        sidecar.to_str().expect("utf8 sidecar"),
        "--",
        "--greet",
        "hello",
    ]));
    let CargoCommand::Hotlap {
        command: CargoHotlapCommand::Cpu(args),
    } = cli.command
    else {
        panic!("expected cpu command");
    };
    let invocation = CargoHotlapCommand::Cpu(args)
        .into_profile_invocation(&runner)
        .expect("wasm profile invocation");

    assert_eq!(
        invocation.command,
        tokens(&[
            "wasmtime",
            "run",
            "--dir",
            ".",
            wasm.to_str().expect("utf8 wasm"),
            "--greet",
            "hello",
        ])
    );
}

#[test]
fn detects_wasm_target_from_cargo_config_build_target() {
    let root = tempfile::tempdir().expect("tempdir");
    let package = root.path().join("package");
    write_package(&package);
    let manifest_path = package.join("Cargo.toml");
    std::fs::create_dir_all(package.join(".cargo")).expect(".cargo");
    std::fs::write(
        package.join(".cargo/config.toml"),
        "[build]\ntarget = \"wasm64-wasip1\"\n\n[target.wasm64-wasip1]\nrunner = \"wasmtime\"\n",
    )
    .expect("config");
    let wasm = package.join("target/wasm64-wasip1/release/demo.wasm");
    std::fs::create_dir_all(wasm.parent().expect("wasm parent")).expect("wasm dir");
    std::fs::write(&wasm, wasm_with_custom_sections(&["name", ".debug_info"]))
        .expect("wasm artifact");
    let runner = RecordingRunner::new(cargo_artifact_messages(&manifest_path, &wasm));

    let cli = CargoCli::parse_from(hotlap::cargo_cli::normalize_cargo_args([
        "cargo-hotlap",
        "cpu",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest"),
    ]));
    let CargoCommand::Hotlap {
        command: CargoHotlapCommand::Cpu(args),
    } = cli.command
    else {
        panic!("expected cpu command");
    };
    let invocation = CargoHotlapCommand::Cpu(args)
        .into_profile_invocation(&runner)
        .expect("wasm profile invocation from config target");

    assert_eq!(
        invocation.command,
        tokens(&["wasmtime", "run", wasm.to_str().expect("utf8 wasm"),])
    );
}

#[test]
fn rejects_missing_wasm_debug_sidecar_before_building() {
    let root = tempfile::tempdir().expect("tempdir");
    let package = root.path().join("package");
    write_package(&package);
    let manifest_path = package.join("Cargo.toml");
    let runner = RecordingRunner::new(Vec::new());
    let missing = package.join("missing.debug.wasm");

    let cli = CargoCli::parse_from(hotlap::cargo_cli::normalize_cargo_args([
        "cargo-hotlap",
        "cpu",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest"),
        "--wasm-debug",
        missing.to_str().expect("utf8 sidecar"),
    ]));
    let CargoCommand::Hotlap {
        command: CargoHotlapCommand::Cpu(args),
    } = cli.command
    else {
        panic!("expected cpu command");
    };
    let error = CargoHotlapCommand::Cpu(args)
        .into_profile_invocation(&runner)
        .expect_err("missing sidecar should fail");

    assert!(
        error.to_string().contains("--wasm-debug sidecar"),
        "{error}"
    );
    assert!(error.to_string().contains("does not exist"), "{error}");
    assert_eq!(runner.commands(), []);
}
