use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use clap::{CommandFactory, Parser};
use hotlap::cargo_cli::{
    CargoCli, CargoCommand, CargoHotlapCommand, build_runtime_hooks_rustflags,
    normalize_cargo_args, resolve_runtime_hooks_target_dir,
};
use hotlap::cli::AsyncBackendChoice;
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use serde_json::json;

#[test]
fn build_runtime_hooks_rustflags_appends_cfg_when_no_flags_set() {
    assert_eq!(
        build_runtime_hooks_rustflags(None, None, &[]),
        "--cfg\x1ftokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_preserves_config_flags_and_appends_cfg() {
    let config_flags = vec![
        "-C".to_owned(),
        "target-cpu=native".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
    ];
    assert_eq!(
        build_runtime_hooks_rustflags(None, None, &config_flags),
        "-C\x1ftarget-cpu=native\x1f-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_rustflags_overrides_config_flags() {
    let config_flags = vec!["--cfg".to_owned(), "from_config".to_owned()];
    let result = build_runtime_hooks_rustflags(
        None,
        Some("  -C\ttarget-cpu=native  -D warnings  "),
        &config_flags,
    );
    assert_eq!(
        result,
        "-C\x1ftarget-cpu=native\x1f-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_empty_rustflags_overrides_config_flags() {
    let config_flags = vec!["--cfg".to_owned(), "from_config".to_owned()];
    assert_eq!(
        build_runtime_hooks_rustflags(None, Some(""), &config_flags),
        "--cfg\x1ftokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_encoded_overrides_rustflags_and_config() {
    let config_flags = vec!["--cfg".to_owned(), "from_config".to_owned()];
    let encoded = "-C\x1flink-arg=-Wl,-rpath,/tmp/my lib\x1f-D\x1fwarnings";
    let result =
        build_runtime_hooks_rustflags(Some(encoded), Some("--cfg from_env"), &config_flags);
    assert_eq!(
        result,
        "-C\x1flink-arg=-Wl,-rpath,/tmp/my lib\x1f-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_empty_encoded_overrides_rustflags_and_config() {
    let config_flags = vec!["--cfg".to_owned(), "from_config".to_owned()];
    assert_eq!(
        build_runtime_hooks_rustflags(Some(""), Some("--cfg from_env"), &config_flags),
        "--cfg\x1ftokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_deduplicates_separate_and_equals_forms() {
    let encoded_separate = "-C\x1fdebuginfo=2\x1f--cfg\x1ftokio_unstable";
    assert_eq!(
        build_runtime_hooks_rustflags(Some(encoded_separate), None, &[]),
        encoded_separate
    );

    let encoded_equals = "--cfg=tokio_unstable\x1f-C\x1fdebuginfo=2";
    assert_eq!(
        build_runtime_hooks_rustflags(Some(encoded_equals), None, &[]),
        encoded_equals
    );

    assert_eq!(
        build_runtime_hooks_rustflags(None, Some("-D warnings --cfg tokio_unstable"), &[]),
        "-D\x1fwarnings\x1f--cfg\x1ftokio_unstable"
    );
    assert_eq!(
        build_runtime_hooks_rustflags(None, Some("-D warnings --cfg=tokio_unstable"), &[]),
        "-D\x1fwarnings\x1f--cfg=tokio_unstable"
    );

    let config_separate = vec!["--cfg".to_owned(), "tokio_unstable".to_owned()];
    assert_eq!(
        build_runtime_hooks_rustflags(None, None, &config_separate),
        "--cfg\x1ftokio_unstable"
    );

    let config_equals = vec!["--cfg=tokio_unstable".to_owned()];
    assert_eq!(
        build_runtime_hooks_rustflags(None, None, &config_equals),
        "--cfg=tokio_unstable"
    );
}

#[test]
fn build_runtime_hooks_rustflags_does_not_deduplicate_similar_cfgs() {
    assert_eq!(
        build_runtime_hooks_rustflags(None, Some("--cfg tokio_unstable_extra"), &[]),
        "--cfg\x1ftokio_unstable_extra\x1f--cfg\x1ftokio_unstable"
    );
    assert_eq!(
        build_runtime_hooks_rustflags(None, Some("--cfg=tokio_unstable_extra"), &[]),
        "--cfg=tokio_unstable_extra\x1f--cfg\x1ftokio_unstable"
    );
    assert_eq!(
        build_runtime_hooks_rustflags(Some("--cfg\x1fother\x1ftokio_unstable"), None, &[]),
        "--cfg\x1fother\x1ftokio_unstable\x1f--cfg\x1ftokio_unstable"
    );
}

#[test]
fn resolve_runtime_hooks_target_dir_isolates_by_default_and_honors_override() {
    let base = Path::new("/workspace/target");
    assert_eq!(
        resolve_runtime_hooks_target_dir(base, None),
        PathBuf::from("/workspace/target/hotlap-runtime-hooks")
    );

    let explicit = Path::new("/custom/hooks-target");
    assert_eq!(
        resolve_runtime_hooks_target_dir(base, Some(explicit)),
        PathBuf::from("/custom/hooks-target")
    );
}

#[test]
fn rejects_runtime_hooks_on_non_async_subcommands_before_cargo() {
    for subcommand in ["cpu", "memory", "offcpu", "latency"] {
        let runner = RecordingRunner::default();
        let cli = CargoCli::try_parse_from(normalize_cargo_args([
            "cargo",
            "hotlap",
            subcommand,
            "--runtime-hooks",
            "--manifest-path",
            "/nonexistent/hotlap-runtime-hooks-test/Cargo.toml",
        ]))
        .expect("parse cargo hotlap subcommand");

        let error = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect_err("non-async --runtime-hooks must fail");
        let message = error.to_string();
        assert!(
            message.contains("--runtime-hooks"),
            "unexpected error for {subcommand}: {message}"
        );
        assert!(
            message.contains("cargo hotlap async"),
            "unexpected error for {subcommand}: {message}"
        );
        assert!(
            message.contains(subcommand),
            "unexpected error for {subcommand}: {message}"
        );
        assert_eq!(runner.commands(), [] as [CommandSpec; 0]);
    }
}

#[test]
fn rejects_runtime_hooks_in_attach_only_async_mode_before_cargo() {
    let runner = RecordingRunner::default();
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--async-endpoint",
        "http://127.0.0.1:6669",
        "--runtime-hooks",
    ]))
    .expect("parse attach-only async command");

    let error = cli
        .command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect_err("attach-only --runtime-hooks must fail");
    assert!(error.to_string().contains("--runtime-hooks"));
    assert_eq!(runner.commands(), [] as [CommandSpec; 0]);
}

#[test]
fn reorders_leading_runtime_hooks_before_async_subcommand() {
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "--runtime-hooks",
        "async",
        "--bin",
        "demo",
    ]))
    .expect("parse leading --runtime-hooks");

    let CargoCommand::Hotlap {
        command: CargoHotlapCommand::Async(args),
    } = cli.command
    else {
        panic!("expected async command");
    };
    assert!(args.runtime_hooks);
    assert_eq!(args.bin.as_deref(), Some("demo"));
}

#[test]
fn async_help_documents_runtime_hooks_within_100_columns() {
    let command = CargoCli::command();
    let mut async_cmd = command
        .find_subcommand("hotlap")
        .expect("hotlap subcommand")
        .find_subcommand("async")
        .expect("async subcommand")
        .clone();

    let short_help = async_cmd.render_help().to_string();
    let long_help = async_cmd.render_long_help().to_string();

    for help in [&short_help, &long_help] {
        assert!(
            help.contains("--runtime-hooks"),
            "help is missing --runtime-hooks:\n{help}"
        );
        assert!(
            help.contains("tokio_unstable"),
            "help is missing tokio_unstable:\n{help}"
        );
        for line in help
            .lines()
            .filter(|line| line.contains("--runtime-hooks") || line.contains("tokio_unstable"))
        {
            assert!(
                line.chars().count() <= 100,
                "help line exceeds 100 columns ({}): {line:?}",
                line.chars().count()
            );
        }
    }
}

#[test]
fn rejects_runtime_hooks_with_os_threads_backend_before_cargo() {
    let runner = RecordingRunner::default();
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--runtime-hooks",
        "--async-backend",
        "os-threads",
        "--manifest-path",
        "/nonexistent/hotlap-runtime-hooks-test/Cargo.toml",
    ]))
    .expect("parse async --runtime-hooks --async-backend os-threads");

    let error = cli
        .command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect_err("runtime-hooks with os-threads must fail");
    let message = error.to_string();
    assert!(message.contains("--runtime-hooks"), "{message}");
    assert!(message.contains("os-threads"), "{message}");
    assert_eq!(runner.commands(), [] as [CommandSpec; 0]);
}

#[test]
fn runtime_hooks_defaults_async_backend_to_hstl_and_preserves_host_target_flags() {
    let host = rustc_host_triple();
    let root = tempfile::tempdir().expect("tempdir");
    let cargo_home = tempfile::tempdir().expect("cargo home");
    let target_dir = tempfile::tempdir().expect("target dir");
    let manifest_path = write_basic_package(root.path(), "demo");
    std::fs::create_dir_all(root.path().join(".cargo")).expect(".cargo dir");
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        format!(
            "[build]\nrustflags = [\"-D\", \"warnings\"]\n[target.{host}]\nrustflags = [\"-C\", \"target-cpu=native\", \"-C\", \"link-arg=a]b\"]\n"
        ),
    )
    .expect("write config.toml");

    let _env = ScopedEnvDir::enter(root.path(), cargo_home.path(), target_dir.path());
    let runner = CargoArtifactRunner::new(&manifest_path, "demo", &root.path().join("demo"));
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--runtime-hooks",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest path"),
    ]))
    .expect("parse runtime-hooks async command");

    let invocation = cli
        .command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect("runtime-hooks invocation");
    assert_eq!(invocation.async_backend, Some(AsyncBackendChoice::Hstl));
    assert_eq!(
        captured_encoded_rustflags(&runner).as_deref(),
        Some("-C\x1ftarget-cpu=native\x1f-C\x1flink-arg=a]b\x1f--cfg\x1ftokio_unstable")
    );
}

#[test]
fn runtime_hooks_preserves_cfg_target_section_flags() {
    let root = tempfile::tempdir().expect("tempdir");
    let cargo_home = tempfile::tempdir().expect("cargo home");
    let target_dir = tempfile::tempdir().expect("target dir");
    let manifest_path = write_basic_package(root.path(), "demo");
    std::fs::create_dir_all(root.path().join(".cargo")).expect(".cargo dir");
    let cfg_predicate = if cfg!(unix) { "unix" } else { "windows" };
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        format!("[target.'cfg({cfg_predicate})']\nrustflags = [\"-C\", \"opt-level=2\"]\n"),
    )
    .expect("write config.toml");

    let _env = ScopedEnvDir::enter(root.path(), cargo_home.path(), target_dir.path());
    let runner = CargoArtifactRunner::new(&manifest_path, "demo", &root.path().join("demo"));
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--runtime-hooks",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest path"),
    ]))
    .expect("parse runtime-hooks async command");

    cli.command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect("runtime-hooks invocation");
    assert_eq!(
        captured_encoded_rustflags(&runner).as_deref(),
        Some("-C\x1fopt-level=2\x1f--cfg\x1ftokio_unstable")
    );
}

#[test]
fn runtime_hooks_reads_cargo_home_config() {
    let root = tempfile::tempdir().expect("tempdir");
    let cargo_home = tempfile::tempdir().expect("cargo home");
    let target_dir = tempfile::tempdir().expect("target dir");
    let manifest_path = write_basic_package(root.path(), "demo");
    std::fs::write(
        cargo_home.path().join("config.toml"),
        "[build]\nrustflags = [\"-C\", \"debuginfo=1\"]\n",
    )
    .expect("write CARGO_HOME config.toml");

    let _env = ScopedEnvDir::enter(root.path(), cargo_home.path(), target_dir.path());
    let runner = CargoArtifactRunner::new(&manifest_path, "demo", &root.path().join("demo"));
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--runtime-hooks",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest path"),
    ]))
    .expect("parse runtime-hooks async command");

    cli.command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect("runtime-hooks invocation");
    assert_eq!(
        captured_encoded_rustflags(&runner).as_deref(),
        Some("-C\x1fdebuginfo=1\x1f--cfg\x1ftokio_unstable")
    );
}

#[test]
fn runtime_hooks_prefers_legacy_config_over_config_toml() {
    let root = tempfile::tempdir().expect("tempdir");
    let cargo_home = tempfile::tempdir().expect("cargo home");
    let target_dir = tempfile::tempdir().expect("target dir");
    let manifest_path = write_basic_package(root.path(), "demo");
    std::fs::create_dir_all(root.path().join(".cargo")).expect(".cargo dir");
    std::fs::write(
        root.path().join(".cargo/config"),
        "[build]\nrustflags = [\"-C\", \"from-legacy=1\"]\n",
    )
    .expect("write legacy config");
    std::fs::write(
        root.path().join(".cargo/config.toml"),
        "[build]\nrustflags = [\"-C\", \"from-toml=1\"]\n",
    )
    .expect("write config.toml");

    let _env = ScopedEnvDir::enter(root.path(), cargo_home.path(), target_dir.path());
    let runner = CargoArtifactRunner::new(&manifest_path, "demo", &root.path().join("demo"));
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--runtime-hooks",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest path"),
    ]))
    .expect("parse runtime-hooks async command");

    cli.command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect("runtime-hooks invocation");
    assert_eq!(
        captured_encoded_rustflags(&runner).as_deref(),
        Some("-C\x1ffrom-legacy=1\x1f--cfg\x1ftokio_unstable")
    );
}

#[test]
fn runtime_hooks_prefers_target_config_over_build_env_rustflags() {
    let temp = tempfile::tempdir().expect("tempdir");
    let project = temp.path().join("project");
    let cargo_home = temp.path().join("cargo-home");
    let target_dir = temp.path().join("target");
    std::fs::create_dir_all(project.join(".cargo")).expect(".cargo");
    std::fs::create_dir_all(&cargo_home).expect("cargo_home");
    let manifest_path = write_basic_package(&project, "target-precedence");
    let host = rustc_host_triple();
    std::fs::write(
        project.join(".cargo/config.toml"),
        format!("[target.{host}]\nrustflags = [\"--cfg\", \"required_cfg\"]\n"),
    )
    .expect("config.toml");

    let _env = ScopedEnvDir::enter(&project, &cargo_home, &target_dir);
    // SAFETY: ENV_LOCK is held by `_env`.
    unsafe {
        std::env::set_var("CARGO_BUILD_RUSTFLAGS", "--cfg build_cfg");
    }
    let runner = CargoArtifactRunner::new(
        &manifest_path,
        "target-precedence",
        &target_dir.join("release/target-precedence"),
    );
    let cli = CargoCli::try_parse_from(normalize_cargo_args([
        "cargo",
        "hotlap",
        "async",
        "--runtime-hooks",
        "--manifest-path",
        manifest_path.to_str().expect("utf8 manifest path"),
    ]))
    .expect("parse runtime-hooks async command");
    let _invocation = cli
        .command
        .hotlap_command()
        .into_profile_invocation(&runner)
        .expect("runtime-hooks invocation");
    assert_eq!(
        captured_encoded_rustflags(&runner).as_deref(),
        Some("--cfg\x1frequired_cfg\x1f--cfg\x1ftokio_unstable")
    );
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedEnvDir {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev_dir: PathBuf,
    prev_vars: Vec<(&'static str, Option<OsString>)>,
}

impl ScopedEnvDir {
    fn enter(cwd: &Path, cargo_home: &Path, target_dir: &Path) -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev_dir = std::env::current_dir().expect("current_dir");
        let keys = [
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_BUILD_TARGET",
        ];
        let prev_vars = keys
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
        // SAFETY: ENV_LOCK serializes all cwd and environment mutations in this test binary.
        unsafe {
            std::env::set_var("CARGO_HOME", cargo_home);
        }
        // SAFETY: ENV_LOCK serializes all cwd and environment mutations in this test binary.
        unsafe {
            std::env::set_var("CARGO_TARGET_DIR", target_dir);
        }
        // SAFETY: ENV_LOCK serializes all cwd and environment mutations in this test binary.
        unsafe {
            std::env::remove_var("CARGO_ENCODED_RUSTFLAGS");
        }
        // SAFETY: ENV_LOCK serializes all cwd and environment mutations in this test binary.
        unsafe {
            std::env::remove_var("RUSTFLAGS");
        }
        // SAFETY: ENV_LOCK serializes all cwd and environment mutations in this test binary.
        unsafe {
            std::env::remove_var("CARGO_BUILD_RUSTFLAGS");
        }
        // SAFETY: ENV_LOCK serializes all cwd and environment mutations in this test binary.
        unsafe {
            std::env::remove_var("CARGO_BUILD_TARGET");
        }
        std::env::set_current_dir(cwd).expect("set_current_dir");
        Self {
            _guard: guard,
            prev_dir,
            prev_vars,
        }
    }
}

impl Drop for ScopedEnvDir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev_dir);
        for (key, value) in &self.prev_vars {
            if let Some(value) = value {
                // SAFETY: ENV_LOCK is held until Drop completes.
                unsafe {
                    std::env::set_var(key, value);
                }
            } else {
                // SAFETY: ENV_LOCK is held until Drop completes.
                unsafe {
                    std::env::remove_var(key);
                }
            }
        }
    }
}

fn rustc_host_triple() -> String {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let output = std::process::Command::new(rustc)
        .arg("-vV")
        .output()
        .expect("run rustc -vV");
    assert!(output.status.success(), "rustc -vV failed");
    String::from_utf8(output.stdout)
        .expect("rustc -vV utf8")
        .lines()
        .find_map(|line| line.strip_prefix("host: ").map(str::trim))
        .expect("host line in rustc -vV")
        .to_owned()
}

fn write_basic_package(root: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(root.join("src")).expect("src dir");
    let manifest_path = root.join("Cargo.toml");
    std::fs::write(
        &manifest_path,
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
    )
    .expect("Cargo.toml");
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
    manifest_path
}

fn captured_encoded_rustflags(runner: &CargoArtifactRunner) -> Option<String> {
    runner
        .commands()
        .iter()
        .find(|cmd| cmd.program == "cargo")
        .and_then(|cmd| {
            cmd.env
                .iter()
                .find(|(key, _)| key == "CARGO_ENCODED_RUSTFLAGS")
                .map(|(_, val)| val.clone())
        })
}

struct CargoArtifactRunner {
    commands: Mutex<Vec<CommandSpec>>,
    stdout: Vec<u8>,
}

impl CargoArtifactRunner {
    fn new(manifest_path: &Path, target_name: &str, executable: &Path) -> Self {
        let manifest_parent = manifest_path.parent().expect("manifest parent");
        let artifact = json!({
            "reason": "compiler-artifact",
            "package_id": format!("path+file://{}#{target_name}@0.1.0", manifest_parent.display()),
            "manifest_path": manifest_path,
            "target": {
                "kind": ["bin"],
                "crate_types": ["bin"],
                "name": target_name,
                "src_path": manifest_parent.join("src/main.rs"),
                "edition": "2024",
                "doc": true,
                "doctest": false,
                "test": true
            },
            "profile": {
                "opt_level": "3",
                "debuginfo": 2,
                "debug_assertions": false,
                "overflow_checks": false,
                "test": false
            },
            "features": [],
            "filenames": [executable],
            "executable": executable,
            "fresh": false
        });
        let build_finished = json!({
            "reason": "build-finished",
            "success": true
        });
        Self {
            commands: Mutex::new(Vec::new()),
            stdout: format!("{artifact}\n{build_finished}\n").into_bytes(),
        }
    }

    fn commands(&self) -> Vec<CommandSpec> {
        self.commands.lock().expect("commands lock").clone()
    }
}

impl CommandRunner for CargoArtifactRunner {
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

#[derive(Default)]
struct RecordingRunner {
    commands: Mutex<Vec<CommandSpec>>,
}

impl RecordingRunner {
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
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}
