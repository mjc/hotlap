use std::collections::BTreeSet;

use proptest::prelude::*;

#[cfg(unix)]
#[test]
fn path_search_skips_non_executable_candidates() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let blocked = directory.path().join("blocked");
    let usable = directory.path().join("usable");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::create_dir(&usable).unwrap();
    for (dir, mode) in [(&blocked, 0o644), (&usable, 0o755)] {
        let tool = dir.join("perf");
        std::fs::write(&tool, "#!/bin/sh\nprintf 'perf version test\\n'\n").unwrap();
        std::fs::set_permissions(tool, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let path = std::env::join_paths([&blocked, &usable]).unwrap();
    assert_eq!(
        find_executable_on_path("perf", Some(&path)),
        Some(usable.join("perf"))
    );
    let blocked_path = std::env::join_paths([&blocked]).unwrap();
    assert_eq!(find_executable_on_path("perf", Some(&blocked_path)), None);
}
#[cfg(unix)]
#[test]
fn path_search_matches_native_shell_execute_permissions() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    executable_stub(first.join("perf"));
    executable_stub(second.join("perf"));
    let path = std::env::join_paths([&first, &second]).unwrap();
    for mode in [0o644, 0o001, 0o010, 0o100, 0o755] {
        std::fs::set_permissions(first.join("perf"), std::fs::Permissions::from_mode(mode))
            .unwrap();
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", "command -v perf"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let selected = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            find_executable_on_path("perf", Some(&path)),
            Some(std::path::PathBuf::from(selected.trim())),
            "mode={mode:o}"
        );
    }
}

use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use hotlap::tools::{
    ResolverContext, SystemToolResolver, ToolKind, ToolSource, ToolSpec, collect_tool_versions,
    find_executable_on_path, required_tools, tool_spec_named,
};
use proptest::string::string_regex;

#[test]
fn optional_gnu_backend_never_falls_back_to_system_addr2line_or_ephemeral_nix() {
    struct NoLaunch;
    impl CommandRunner for NoLaunch {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            panic!("missing private helper must not launch {}", command.program);
        }
    }
    let root = tempfile::tempdir().unwrap();
    // Even available stock GNU and Nix must not be substituted for the
    // private immutable-input protocol.
    executable_stub(root.path().join("addr2line"));
    executable_stub(root.path().join("nix"));
    let mut resolver = SystemToolResolver::new(
        NoLaunch,
        ResolverContext::for_tests(
            "linux",
            root.path(),
            Some(root.path().as_os_str().to_owned()),
            false,
        ),
    );
    let tool = tool_spec_named("hotlap-addr2line").unwrap();
    let error = resolver.resolve(&tool).unwrap_err().to_string();
    assert!(error.contains(".#hotlap-addr2line"));
    assert!(error.contains("--symbolizer rust-addr2line"));
    assert!(!required_tools("linux").contains(&tool));
}

#[test]
fn linux_required_tools_include_nix_managed_profilers() {
    let tools = required_tools("linux");
    let names: Vec<_> = tools.iter().map(|tool| tool.name).collect();

    assert!(names.contains(&"perf"));
    assert!(names.contains(&"inferno-collapse-perf"));
    assert!(names.contains(&"inferno-flamegraph"));
    assert!(names.contains(&"addr2line"));
    assert!(names.contains(&"heaptrack"));
    assert!(names.contains(&"heaptrack_print"));
    assert!(names.contains(&"strace"));
    assert!(names.contains(&"bpftrace"));
    assert!(!names.contains(&"valgrind"));
    assert!(!names.contains(&"tokio-console"));
    assert!(tools.iter().all(|tool| tool.kind == ToolKind::NixManaged));
}

#[test]
fn macos_required_tools_mark_xctrace_as_apple_provided() {
    let tools = required_tools("macos");
    let xctrace = tools
        .iter()
        .find(|tool| tool.name == "xctrace")
        .expect("xctrace tool");

    assert_eq!(xctrace.kind, ToolKind::AppleProvided);
    assert!(tools.iter().any(|tool| tool.name == "inferno-flamegraph"));
    assert!(!tools.iter().any(|tool| tool.name == "tokio-console"));
}

#[test]
fn xctrace_probe_uses_native_version_subcommand() {
    struct XctraceVersion;
    impl CommandRunner for XctraceVersion {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            assert_eq!(command.args, ["version"]);
            Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"xctrace version 27.0\n".to_vec(),
                stderr: Vec::new(),
            })
        }
    }
    let versions = collect_tool_versions(&XctraceVersion, &[hotlap::tools::XCTRACE]);
    assert_eq!(versions[0].version.as_deref(), Some("xctrace version 27.0"));
    assert!(versions[0].error.is_none());
}

#[test]
fn collects_tool_versions_with_version_flag() {
    let runner = VersionRunner;
    let versions = collect_tool_versions(&runner, &[ToolSpec::nix_managed("perf")]);

    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].name, "perf");
    assert_eq!(versions[0].path.as_deref(), Some("perf"));
    assert_eq!(versions[0].source, Some(ToolSource::Path));
    assert_eq!(versions[0].version.as_deref(), Some("perf version 6.9"));
    assert_eq!(versions[0].error, None);
}

#[test]
fn collects_tool_versions_for_inferno_without_fake_version() {
    let runner = InfernoHelpRunner;
    let versions = collect_tool_versions(
        &runner,
        &[tool_spec_named("inferno-flamegraph").expect("inferno-flamegraph")],
    );

    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].name, "inferno-flamegraph");
    assert_eq!(versions[0].path.as_deref(), Some("inferno-flamegraph"));
    assert_eq!(versions[0].source, Some(ToolSource::Path));
    assert_eq!(versions[0].version, None);
    assert_eq!(versions[0].error, None);
}

#[test]
fn collect_tool_versions_does_not_reprobe_when_runner_already_probed_on_resolve() {
    struct ProbingResolverRunner;
    impl CommandRunner for ProbingResolverRunner {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            panic!(
                "already-probed tool must not be spawned a second time: {} {:?}",
                command.program, command.args
            );
        }

        fn probes_on_resolve(&self) -> bool {
            true
        }

        fn resolve_tool(&self, tool: &ToolSpec) -> std::io::Result<hotlap::tools::ResolvedTool> {
            Ok(hotlap::tools::ResolvedTool {
                name: tool.name.to_string(),
                path: format!("/resolved/{}", tool.name),
                source: ToolSource::Path,
                version: None,
                launch_program: format!("/resolved/{}", tool.name),
                launch_args: Vec::new(),
            })
        }
    }

    let tools = [
        tool_spec_named("inferno-flamegraph").unwrap(),
        tool_spec_named("inferno-collapse-perf").unwrap(),
        tool_spec_named("leaks").unwrap(),
        tool_spec_named("malloc_history").unwrap(),
    ];
    let versions = collect_tool_versions(&ProbingResolverRunner, &tools);
    assert_eq!(versions.len(), 4);
    for (tool, version) in tools.iter().zip(&versions) {
        assert_eq!(version.name, tool.name);
        assert_eq!(
            version.path.as_deref(),
            Some(format!("/resolved/{}", tool.name).as_str())
        );
        assert_eq!(version.version, None);
        assert_eq!(version.error, None);
    }
}

#[test]
fn collect_tool_versions_reports_actual_probe_flag_on_failure() {
    struct FailingProbeRunner;
    impl CommandRunner for FailingProbeRunner {
        fn run(&self, _command: &CommandSpec) -> std::io::Result<CommandOutput> {
            Ok(CommandOutput {
                status_code: Some(2),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }

    let cases = [
        (hotlap::tools::XCTRACE, "version"),
        (hotlap::tools::INFERNO_FLAMEGRAPH, "--help"),
        (hotlap::tools::LEAKS, "-help"),
        (hotlap::tools::PERF, "--version"),
    ];
    for (tool, expected_flag) in cases {
        let versions = collect_tool_versions(&FailingProbeRunner, &[tool]);
        assert_eq!(
            versions[0].error.as_deref(),
            Some(format!("{expected_flag} exited with Some(2)").as_str()),
            "tool={}",
            tool.name
        );
    }
}

#[test]
fn resolver_prefers_supported_path_tools() {
    let root = tempfile::tempdir().expect("tempdir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    executable_stub(bin.join("perf"));
    executable_stub(bin.join("nix"));
    let path = std::env::join_paths([bin.as_path()]).expect("join path");
    let mut resolver = SystemToolResolver::new(
        VersionRunner,
        ResolverContext::for_tests("linux", root.path(), Some(path), false),
    );

    let tool_path = resolver
        .resolve(&tool_spec_named("perf").expect("perf tool"))
        .expect("resolve perf");

    assert_eq!(tool_path.path, bin.join("perf").display().to_string());
    assert_eq!(tool_path.source, ToolSource::Path);
    assert_eq!(tool_path.version.as_deref(), Some("perf version 6.9"));
}

#[test]
fn resolver_marks_path_tools_from_current_devenv_shell() {
    let root = tempfile::tempdir().expect("tempdir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    executable_stub(bin.join("inferno-flamegraph"));
    let path = std::env::join_paths([bin.as_path()]).expect("join path");
    let mut resolver = SystemToolResolver::new(
        InfernoHelpRunner,
        ResolverContext::for_tests("linux", root.path(), Some(path), true),
    );

    let tool_path = resolver
        .resolve(&tool_spec_named("inferno-flamegraph").expect("inferno-flamegraph"))
        .expect("resolve inferno-flamegraph");

    assert_eq!(
        tool_path.path,
        bin.join("inferno-flamegraph").display().to_string()
    );
    assert_eq!(tool_path.source, ToolSource::InDevenv);
}

#[test]
fn resolver_rejects_xctrace_wrapper_stub() {
    let root = tempfile::tempdir().expect("tempdir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    executable_stub(bin.join("xctrace"));
    let path = std::env::join_paths([bin.as_path()]).expect("join path");
    let mut resolver = SystemToolResolver::new(
        XctraceWrapperRunner,
        ResolverContext::for_tests("macos", root.path(), Some(path), false),
    );

    let error = resolver
        .resolve(&tool_spec_named("xctrace").expect("xctrace"))
        .expect_err("wrapper should fail");

    assert!(error.to_string().contains("Xcode"));
}

#[test]
fn resolver_reports_missing_path_tool_without_running_nix_shell() {
    let root = tempfile::tempdir().expect("tempdir");
    let project = root.path().join("project/subdir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&bin).expect("bin dir");
    executable_stub(bin.join("nix"));
    let path = std::env::join_paths([bin.as_path()]).expect("join path");
    let runner = NoLaunchRunner;
    let mut resolver = SystemToolResolver::new(
        runner,
        ResolverContext::for_tests("linux", &project, Some(path), false),
    );

    for name in [
        "inferno-flamegraph",
        "inferno-collapse-perf",
        "heaptrack",
        "heaptrack_print",
        "perf",
    ] {
        let error = resolver
            .resolve(&tool_spec_named(name).expect("known tool"))
            .expect_err("missing tool must fail without nix shell");
        let text = error.to_string();

        assert!(text.contains(name), "{name}: {text}");
        assert!(text.contains("Resolution attempts:"), "{name}: {text}");
        assert!(text.contains("PATH: not found"), "{name}: {text}");
        assert!(!text.contains("nixpkgs#"), "{name}: {text}");
        assert!(
            text.contains(&format!(
                "Next step: install `{name}` using your OS package manager"
            )),
            "{name}: {text}"
        );
    }
}

#[test]
fn resolver_reports_path_probe_failure_without_running_nix_shell() {
    let root = tempfile::tempdir().expect("tempdir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    executable_stub(bin.join("inferno-flamegraph"));
    executable_stub(bin.join("nix"));
    let path = std::env::join_paths([bin.as_path()]).expect("join path");
    let runner = PathProbeFailureRunner {
        broken_path: bin.join("inferno-flamegraph").display().to_string(),
    };
    let mut resolver = SystemToolResolver::new(
        runner,
        ResolverContext::for_tests("linux", root.path(), Some(path), false),
    );

    let error = resolver
        .resolve(&tool_spec_named("inferno-flamegraph").expect("inferno-flamegraph"))
        .expect_err("broken PATH tool must fail without nix shell");
    let text = error.to_string();

    assert!(text.contains("probe failed: broken PATH inferno"), "{text}");
    assert!(!text.contains("nixpkgs#"), "{text}");
}

#[test]
fn resolver_reports_missing_path_when_path_is_unset() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut resolver = SystemToolResolver::new(
        InfernoHelpRunner,
        ResolverContext::for_tests("linux", root.path(), None, false),
    );

    let error = resolver
        .resolve(&tool_spec_named("inferno-flamegraph").expect("inferno-flamegraph"))
        .expect_err("resolution should fail");
    let text = error.to_string();

    assert!(text.contains("PATH: not found"));
    assert!(!text.contains("ephemeral nix"));
    assert!(text.contains("Next step: install `inferno-flamegraph` using your OS package manager"));
}

fn executable_stub(path: impl AsRef<std::path::Path>) {
    let path = path.as_ref();
    std::fs::write(path, "").expect("tool stub");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("executable stub");
    }
}

fn supported_tool_names() -> BTreeSet<&'static str> {
    required_tools("linux")
        .into_iter()
        .chain(required_tools("macos"))
        .chain(required_tools("other"))
        .map(|tool| tool.name)
        .collect()
}

proptest! {
    #[test]
    fn property_required_tools_have_unique_round_trippable_names(platform_case in 0_u8..3) {
        let platform = match platform_case {
            0 => "linux",
            1 => "macos",
            _ => "freebsd",
        };
        let tools = required_tools(platform);
        let mut seen = BTreeSet::new();

        for tool in &tools {
            prop_assert!(seen.insert(tool.name));
            prop_assert_eq!(tool_spec_named(tool.name), Some(*tool));
        }

        match platform {
            "linux" => {
                prop_assert!(tools.iter().all(|tool| tool.kind == ToolKind::NixManaged));
                prop_assert!(tools.iter().any(|tool| tool.name == "perf"));
                prop_assert!(tools.iter().any(|tool| tool.name == "heaptrack"));
            }
            "macos" => {
                let apple_provided = tools
                    .iter()
                    .filter(|tool| tool.kind == ToolKind::AppleProvided)
                    .collect::<Vec<_>>();
                prop_assert_eq!(apple_provided.iter().map(|t| t.name).collect::<Vec<_>>(), ["xctrace","leaks","malloc_history"]);
            }
            _ => {
                prop_assert!(tools.iter().all(|tool| tool.kind == ToolKind::NixManaged));
                prop_assert!(tools.iter().all(|tool| tool.name != "xctrace"));
            }
        }
    }

    #[test]
    fn property_unknown_tool_names_do_not_resolve(
        name in string_regex("[a-z][a-z0-9_-]{0,20}").expect("valid tool-name regex"),
    ) {
        let supported = supported_tool_names();
        prop_assume!(!supported.contains(name.as_str()));

        prop_assert_eq!(tool_spec_named(&name), None);
    }

    #[test]
    fn property_find_executable_on_path_prefers_first_file_match(
        command in string_regex("[a-z][a-z0-9_-]{0,12}").expect("valid command-name regex"),
        entries in prop::collection::vec(0_u8..=2, 1..8),
    ) {
        let root = tempfile::tempdir().expect("tempdir");
        let mut path_entries = Vec::with_capacity(entries.len());
        let mut expected = None;

        for (index, state) in entries.iter().enumerate() {
            let directory = root.path().join(format!("bin-{index}"));
            std::fs::create_dir_all(&directory).expect("bin dir");
            let candidate = directory.join(&command);
            match state {
                1 => {
                    std::fs::create_dir_all(&candidate).expect("directory candidate");
                }
                2 => {
                    executable_stub(&candidate);
                    if expected.is_none() {
                        expected = Some(candidate.clone());
                    }
                }
                _ => {}
            }
            path_entries.push(directory);
        }

        let path = std::env::join_paths(&path_entries).expect("join path");

        prop_assert_eq!(
            find_executable_on_path(&command, Some(path.as_os_str())),
            expected
        );
    }
}

struct VersionRunner;

impl CommandRunner for VersionRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        assert_eq!(
            std::path::Path::new(&command.program)
                .file_name()
                .and_then(std::ffi::OsStr::to_str),
            Some("perf")
        );
        assert_eq!(command.args, ["--version"]);
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: b"perf version 6.9\nextra\n".to_vec(),
            stderr: Vec::new(),
        })
    }
}

struct InfernoHelpRunner;

impl CommandRunner for InfernoHelpRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        assert_eq!(
            std::path::Path::new(&command.program)
                .file_name()
                .and_then(std::ffi::OsStr::to_str),
            Some("inferno-flamegraph")
        );
        assert_eq!(command.args, ["--help"]);
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: b"Rust port of the FlameGraph performance profiling tool suite\n".to_vec(),
            stderr: Vec::new(),
        })
    }
}

struct NoLaunchRunner;

impl CommandRunner for NoLaunchRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        panic!("missing tool must not launch {}", command.program);
    }
}

struct PathProbeFailureRunner {
    broken_path: String,
}

impl CommandRunner for PathProbeFailureRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        if command.program == self.broken_path && command.args == ["--help"] {
            return Err(std::io::Error::other("broken PATH inferno"));
        }
        panic!("unexpected command: {command:?}");
    }
}

struct XctraceWrapperRunner;

impl CommandRunner for XctraceWrapperRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        assert!(command.program.ends_with("/xctrace"));
        assert_eq!(command.args, ["version"]);
        Ok(CommandOutput {
            status_code: Some(1),
            stdout: Vec::new(),
            stderr: b"xctrace requires Xcode".to_vec(),
        })
    }
}
