use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use cargo_metadata::{Artifact, ArtifactDebuginfo, Message, MetadataCommand, Package, TargetKind};
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::backends::BackendResult;
use crate::cli::{
    PerfCallGraph, PerfEvent, ProfileInvocation, ProfileKind, SymbolizerKind,
    profile_symbols_enabled,
};
use crate::process::{CommandRunner, CommandSpec};

#[derive(Debug, Clone, Parser)]
#[command(name = "cargo", bin_name = "cargo", version, propagate_version = true)]
#[command(about = "Profile a Rust target built by Cargo with Hot Lap")]
pub struct CargoCli {
    #[command(subcommand)]
    pub command: CargoCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum CargoCommand {
    #[command(
        about = "Build a Rust target and profile it with Hot Lap",
        after_help = "Supported platforms: Linux and macOS.\n\nExamples:\n  cargo hotlap cpu -- --tui        Profile the binary; --tui goes to it\n  cargo hotlap memory -p my-crate  Profile a specific package\n  cargo hotlap async --with-os-threads\n\nRuns are written to hotlap-runs/latest unless --out is given."
    )]
    Hotlap {
        #[command(subcommand)]
        command: CargoHotlapCommand,
    },
}

impl CargoCommand {
    #[must_use]
    pub fn json(&self) -> bool {
        let Self::Hotlap { command } = self;
        match command {
            CargoHotlapCommand::Memory(args)
            | CargoHotlapCommand::Cpu(args)
            | CargoHotlapCommand::Offcpu(args)
            | CargoHotlapCommand::Latency(args)
            | CargoHotlapCommand::Async(args) => args.json,
        }
    }

    #[must_use]
    pub fn hotlap_command(self) -> CargoHotlapCommand {
        match self {
            Self::Hotlap { command } => command,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum UnitTestTargetKind {
    Bin,
    Lib,
}

#[derive(Debug, Clone, Subcommand)]
pub enum CargoHotlapCommand {
    /// Allocations, peak live heap, temporary allocations, and leaks (alias: heap).
    #[command(alias = "heap")]
    Memory(CargoRunArgs),
    /// CPU hotspots and call paths; launch a built target or attach by PID/TID.
    Cpu(CargoRunArgs),
    /// Blocked/waiting threads and scheduler delays (perf sched/bpftrace, System Trace).
    Offcpu(CargoRunArgs),
    /// Syscall counts and duration (alias: syscalls); strace or System Trace.
    #[command(alias = "syscalls")]
    Latency(CargoRunArgs),
    /// OS worker threads, tokio-console task lanes, or both (--with-os-threads).
    Async(CargoRunArgs),
}

impl CargoHotlapCommand {
    fn kind_and_args(&self) -> (ProfileKind, &CargoRunArgs) {
        match self {
            Self::Memory(args) => (ProfileKind::Memory, args),
            Self::Cpu(args) => (ProfileKind::Cpu, args),
            Self::Offcpu(args) => (ProfileKind::Offcpu, args),
            Self::Latency(args) => (ProfileKind::Latency, args),
            Self::Async(args) => (ProfileKind::Async, args),
        }
    }

    #[must_use]
    pub fn is_attach_only(&self) -> bool {
        let (kind, args) = self.kind_and_args();
        is_attach_only_invocation(kind, args)
    }

    /// Builds a profile invocation describing the requested controls without
    /// querying Cargo metadata or building a target.
    #[must_use]
    pub fn preview_profile_invocation(&self) -> ProfileInvocation {
        let (kind, args) = self.kind_and_args();
        ProfileInvocation {
            offcpu_method: args.offcpu_method,
            async_backend: args.async_backend,
            tokio_console_addr: args.tokio_console_addr.clone(),
            beam_sidecar: args.beam_sidecar.clone(),
            with_os_threads: args.with_os_threads,
            kind,
            out: args.out.clone(),
            name: args.name.clone(),
            json: args.json,
            symbols: profile_symbols_enabled(kind, args.no_symbols),
            symbolizer: args.symbolizer,
            frequency: args.frequency,
            event: args.event,
            call_graph: args.call_graph,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs: args.duration_secs,
            command: Vec::new(),
        }
    }

    /// Resolves the selected Cargo target, builds it, and converts the result
    /// into a Hot Lap profile invocation.
    ///
    /// # Errors
    ///
    /// Returns an error when target selection, cargo build output parsing, or
    /// executable resolution fails.
    #[allow(clippy::too_many_lines)]
    pub fn into_profile_invocation<R>(self, runner: &R) -> BackendResult<ProfileInvocation>
    where
        R: CommandRunner,
    {
        let (kind, mut args) = match self {
            Self::Memory(args) => (ProfileKind::Memory, args),
            Self::Cpu(args) => (ProfileKind::Cpu, args),
            Self::Offcpu(args) => (ProfileKind::Offcpu, args),
            Self::Latency(args) => (ProfileKind::Latency, args),
            Self::Async(args) => (ProfileKind::Async, args),
        };

        if args.runtime_hooks && kind != ProfileKind::Async {
            return Err(Box::new(crate::output::StageError::new(
                crate::output::ErrorStage::Preflight,
                format!(
                    "`--runtime-hooks` is only supported with `cargo hotlap async`, not `cargo hotlap {}`",
                    profile_kind_name(kind)
                ),
            )));
        }
        if args.runtime_hooks
            && args.async_backend == Some(crate::cli::AsyncBackendChoice::OsThreads)
        {
            return Err(Box::new(crate::output::StageError::new(
                crate::output::ErrorStage::Preflight,
                "`--runtime-hooks` cannot be combined with `--async-backend os-threads`",
            )));
        }

        let attach_only = is_attach_only_invocation(kind, &args);
        if attach_only && args.runtime_hooks {
            return Err(Box::new(crate::output::StageError::new(
                crate::output::ErrorStage::Preflight,
                "`--runtime-hooks` requires a Cargo build target and cannot be used in attach-only mode",
            )));
        }
        let (artifacts, command, effective_rustflags) = if attach_only {
            (Vec::new(), Vec::new(), None)
        } else {
            let target_kind = auto_select_target(&mut args).map_err(|err| {
                crate::output::StageError::wrap(crate::output::ErrorStage::Cargo, err.as_ref())
            })?;
            let effective_rustflags = args
                .runtime_hooks
                .then(|| compute_runtime_hooks_rustflags(&args));
            let artifacts = build(&args, &target_kind, effective_rustflags.as_deref(), runner)
                .map_err(|err| {
                    crate::output::StageError::wrap(crate::output::ErrorStage::Cargo, err.as_ref())
                })?;
            let command = workload(&args, &artifacts).map_err(|err| {
                crate::output::StageError::wrap(crate::output::ErrorStage::Cargo, err.as_ref())
            })?;
            (artifacts, command, effective_rustflags)
        };
        let mut async_backend = args.async_backend;
        if kind == ProfileKind::Async
            && !attach_only
            && matches!(
                async_backend,
                None | Some(crate::cli::AsyncBackendChoice::Auto)
            )
            && args.tokio_console_addr.is_none()
            && args.offcpu_method.is_none()
        {
            let selected_package_id = selected_artifact_package(&args, &artifacts);
            let include_dev_deps = args.example.is_some()
                || args.test.is_some()
                || args.unit_test.is_some()
                || args.bench.is_some()
                || args.unit_bench.is_some();
            let query = crate::backends::async_runtime::CargoPrereqQuery {
                manifest_path: args.manifest_path.as_deref(),
                package_id: selected_package_id,
                package: args.package.as_deref(),
                features: args.features.as_deref(),
                no_default_features: args.no_default_features,
                target: args.target.as_deref(),
                include_dev_deps,
                effective_rustflags,
            };
            async_backend = select_auto_async_backend(&query).or(async_backend);
        }
        if kind == ProfileKind::Async && args.runtime_hooks && async_backend.is_none() {
            async_backend = Some(crate::cli::AsyncBackendChoice::Hstl);
        }

        Ok(ProfileInvocation {
            offcpu_method: args.offcpu_method,
            async_backend,
            tokio_console_addr: args.tokio_console_addr,
            beam_sidecar: args.beam_sidecar,
            with_os_threads: args.with_os_threads,
            kind,
            out: args.out,
            name: args.name,
            json: args.json,
            symbols: profile_symbols_enabled(kind, args.no_symbols),
            symbolizer: args.symbolizer,
            frequency: args.frequency,
            event: args.event,
            call_graph: args.call_graph,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs: args.duration_secs,
            command,
        })
    }
}

const fn profile_kind_name(kind: ProfileKind) -> &'static str {
    match kind {
        ProfileKind::Memory => "memory",
        ProfileKind::Cpu => "cpu",
        ProfileKind::Offcpu => "offcpu",
        ProfileKind::Latency => "latency",
        ProfileKind::Async => "async",
    }
}

fn is_attach_only_invocation(kind: ProfileKind, args: &CargoRunArgs) -> bool {
    kind == ProfileKind::Async
        && args.tokio_console_addr.is_some()
        && args.package.is_none()
        && args.manifest_path.is_none()
        && args.target.is_none()
        && args.bin.is_none()
        && args.example.is_none()
        && args.test.is_none()
        && args.bench.is_none()
        && args.unit_test.is_none()
        && args.unit_bench.is_none()
        && args.trailing_arguments.is_empty()
}

fn select_auto_async_backend(
    query: &crate::backends::async_runtime::CargoPrereqQuery<'_>,
) -> Option<crate::cli::AsyncBackendChoice> {
    let collectors = crate::backends::async_collectors();
    for collector in collectors {
        if let Some(probe) = collector.probe_cargo(query) {
            if probe.ready {
                return Some(collector.backend_choice());
            }
            if probe.detected
                && let Some(remediation) = probe.remediation
            {
                eprintln!(
                    "note: {} async instrumentation detected but not enabled ({remediation}); falling back to OS worker-thread profiling",
                    collector.runtime().as_str()
                );
            }
        }
    }
    if !collectors
        .iter()
        .any(|c| c.backend_choice() == crate::cli::AsyncBackendChoice::TokioConsole)
        && let Some(prereqs) =
            crate::backends::async_runtime::inspect_tokio_console_prereqs_for_query(query)
        && prereqs.has_console_subscriber
        && let Some(remediation) = prereqs.remediation()
    {
        eprintln!(
            "note: console-subscriber detected but Tokio task profiling not enabled ({remediation}); falling back to OS worker-thread profiling"
        );
    }
    None
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Args)]
pub struct CargoRunArgs {
    /// Override automatic blocked-time recorder selection.
    #[arg(long, value_enum)]
    pub offcpu_method: Option<crate::cli::OffcpuChoice>,
    /// Select async profiling backend.
    #[arg(long, value_enum)]
    pub async_backend: Option<crate::cli::AsyncBackendChoice>,
    /// Attach to an async profiling endpoint (`http://...` or `file://localhost/...`).
    #[arg(long = "async-endpoint", alias = "tokio-console-addr")]
    pub tokio_console_addr: Option<String>,
    /// Read consented BEAM sidecar evidence from a private local path.
    #[arg(long, value_name = "PATH")]
    pub beam_sidecar: Option<std::path::PathBuf>,
    /// Capture OS worker-thread scheduling alongside async task profiling.
    #[arg(long)]
    pub with_os_threads: bool,
    /// Build with `--cfg tokio_unstable` in an isolated target dir (async only).
    #[arg(long)]
    pub runtime_hooks: bool,
    /// Build in the dev profile instead of release.
    #[arg(long)]
    pub dev: bool,

    /// Cargo profile to build with.
    #[arg(long)]
    pub profile: Option<String>,

    /// Package to build (short: -p).
    #[arg(short, long)]
    pub package: Option<String>,

    /// Binary target to build (short: -b).
    #[arg(short, long, group = "exec-target")]
    pub bin: Option<String>,

    /// Example target to build.
    #[arg(long, group = "exec-target")]
    pub example: Option<String>,

    /// Integration test target to build.
    #[arg(long, group = "exec-target")]
    pub test: Option<String>,

    /// Unit test target to build (optional target name).
    #[arg(long, group = "exec-target")]
    pub unit_test: Option<Option<String>>,

    /// Restrict unit test/bench discovery to `bin` or `lib` targets.
    #[arg(long)]
    pub unit_test_kind: Option<UnitTestTargetKind>,

    /// Unit benchmark target to build (optional target name).
    #[arg(long, group = "exec-target")]
    pub unit_bench: Option<Option<String>>,

    /// Benchmark target to build.
    #[arg(long, group = "exec-target")]
    pub bench: Option<String>,

    /// Path to `Cargo.toml`.
    #[arg(long)]
    pub manifest_path: Option<PathBuf>,

    /// Features to enable, comma- or space-separated (short: -F).
    #[arg(short = 'F', long)]
    pub features: Option<String>,

    /// Disable default features.
    #[arg(long)]
    pub no_default_features: bool,

    /// Build with the release profile (the default unless --dev).
    #[arg(short, long)]
    pub release: bool,

    /// Build for this target triple.
    #[arg(long)]
    pub target: Option<String>,

    /// Output directory for this run (default: `hotlap-runs/latest`).
    #[arg(long)]
    pub out: Option<PathBuf>,

    /// Human-readable run name recorded in the run manifest.
    #[arg(long)]
    pub name: Option<String>,

    /// Print the run manifest as JSON on stdout.
    #[arg(long)]
    pub json: bool,

    /// Skip symbol resolution in the resulting flamegraph.
    #[arg(long = "no-symbols")]
    pub no_symbols: bool,

    /// Symbolizer used to resolve addresses to function names.
    #[arg(long, value_enum, default_value_t = SymbolizerKind::RustAddr2line)]
    pub symbolizer: SymbolizerKind,

    /// Sampling frequency in Hz.
    #[arg(long, default_value_t = 997)]
    pub frequency: u32,

    /// Linux perf event source.
    #[arg(long, value_enum, default_value_t = PerfEvent::Default)]
    pub event: PerfEvent,

    /// Linux perf call-graph unwinding mode.
    #[arg(long, value_enum, default_value_t = PerfCallGraph::Dwarf)]
    pub call_graph: PerfCallGraph,

    /// Attach duration in seconds (attach targets only).
    #[arg(long, default_value_t = crate::cli::DEFAULT_PROFILE_DURATION_SECS)]
    pub duration_secs: u32,

    /// Arguments passed to the profiled binary after `--`.
    #[arg(last = true)]
    pub trailing_arguments: Vec<String>,
}

#[derive(Clone, Debug)]
struct BinaryTarget {
    package: String,
    target: String,
    kind: Vec<TargetKind>,
}

impl std::fmt::Display for BinaryTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "target {} in package {}",
            self.target, self.package
        )
    }
}

#[must_use]
pub fn normalize_cargo_args<I, T>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut normalized: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if normalized.is_empty() {
        normalized.push(OsString::from("cargo"));
    } else {
        normalized[0] = OsString::from("cargo");
    }
    if normalized
        .get(1)
        .is_none_or(|arg| arg.as_os_str() != OsStr::new("hotlap"))
    {
        normalized.insert(1, OsString::from("hotlap"));
    }
    reorder_leading_cargo_build_args(normalized)
}

fn reorder_leading_cargo_build_args(args: Vec<OsString>) -> Vec<OsString> {
    if args.len() < 4 {
        return args;
    }

    let mut index = 2usize;
    while index < args.len() {
        let token = args[index].to_string_lossy();
        if is_profile_kind(&token) {
            if index == 2 {
                return args;
            }
            let mut reordered = Vec::with_capacity(args.len());
            reordered.extend(args[..2].iter().cloned());
            reordered.push(args[index].clone());
            reordered.extend(args[2..index].iter().cloned());
            reordered.extend(args[index + 1..].iter().cloned());
            return reordered;
        }
        if token == "--" {
            return args;
        }
        let Some(consumed) = leading_cargo_build_arg_len(&args, index) else {
            return args;
        };
        index += consumed;
    }

    args
}

fn is_profile_kind(token: &str) -> bool {
    matches!(
        token,
        "memory" | "heap" | "cpu" | "offcpu" | "latency" | "syscalls" | "async"
    )
}

fn leading_cargo_build_arg_len(args: &[OsString], index: usize) -> Option<usize> {
    let token = args[index].to_string_lossy();

    if has_inline_value(
        &token,
        &[
            "--profile",
            "--package",
            "--bin",
            "--example",
            "--test",
            "--bench",
            "--manifest-path",
            "--features",
            "--target",
            "--unit-test-kind",
        ],
    ) {
        return Some(1);
    }

    if matches!(
        token.as_ref(),
        "--dev" | "--no-default-features" | "--release" | "-r" | "--runtime-hooks"
    ) {
        return Some(1);
    }

    if matches!(
        token.as_ref(),
        "--profile"
            | "--package"
            | "-p"
            | "--bin"
            | "-b"
            | "--example"
            | "--test"
            | "--bench"
            | "--manifest-path"
            | "--features"
            | "-F"
            | "--target"
            | "--unit-test-kind"
    ) {
        return Some(if index + 1 < args.len() { 2 } else { 1 });
    }

    if matches!(token.as_ref(), "--unit-test" | "--unit-bench") {
        let next = args.get(index + 1).map(|value| value.to_string_lossy());
        let consumes_value = next
            .as_ref()
            .is_some_and(|next| !next.starts_with('-') && !is_profile_kind(next));
        return Some(if consumes_value { 2 } else { 1 });
    }

    None
}

fn has_inline_value(token: &str, flags: &[&str]) -> bool {
    flags.iter().any(|flag| {
        token.len() > flag.len()
            && token.starts_with(flag)
            && token.as_bytes().get(flag.len()) == Some(&b'=')
    })
}

fn auto_select_target(args: &mut CargoRunArgs) -> BackendResult<Vec<TargetKind>> {
    if args.bin.is_none()
        && args.bench.is_none()
        && args.example.is_none()
        && args.test.is_none()
        && args.unit_test.is_none()
        && args.unit_bench.is_none()
    {
        let target = find_unique_target(
            &[TargetKind::Bin],
            args.package.as_deref(),
            args.manifest_path.as_deref(),
            None,
        )?;
        args.bin = Some(target.target);
        args.package = Some(target.package);
        Ok(target.kind)
    } else if let Some(unit_test) = args.unit_test.clone() {
        let kinds = match args.unit_test_kind {
            Some(UnitTestTargetKind::Bin) => &[TargetKind::Bin][..],
            Some(UnitTestTargetKind::Lib) => &[TargetKind::Lib, TargetKind::RLib],
            None => &[TargetKind::Bin, TargetKind::Lib, TargetKind::RLib],
        };
        let target = find_unique_target(
            kinds,
            args.package.as_deref(),
            args.manifest_path.as_deref(),
            unit_test.as_deref(),
        )?;
        args.unit_test = Some(Some(target.target));
        args.package = Some(target.package);
        Ok(target.kind)
    } else if let Some(unit_bench) = args.unit_bench.clone() {
        let kinds = match args.unit_test_kind {
            Some(UnitTestTargetKind::Bin) => &[TargetKind::Bin][..],
            Some(UnitTestTargetKind::Lib) => &[TargetKind::Lib, TargetKind::RLib],
            None => &[TargetKind::Bin, TargetKind::Lib, TargetKind::RLib],
        };
        let target = find_unique_target(
            kinds,
            args.package.as_deref(),
            args.manifest_path.as_deref(),
            unit_bench.as_deref(),
        )?;
        args.unit_bench = Some(Some(target.target));
        args.package = Some(target.package);
        Ok(target.kind)
    } else {
        Ok(Vec::new())
    }
}

/// Builds a `CARGO_ENCODED_RUSTFLAGS` value that enables `tokio_unstable`.
///
/// Follows Cargo precedence (`CARGO_ENCODED_RUSTFLAGS` over `RUSTFLAGS` over
/// `config_flags`), preserves existing flags in order, and appends
/// `--cfg\x1ftokio_unstable` only when neither `--cfg tokio_unstable` nor
/// `--cfg=tokio_unstable` is already present.
#[must_use]
pub fn build_runtime_hooks_rustflags(
    existing_encoded: Option<&str>,
    existing_rustflags: Option<&str>,
    config_flags: &[String],
) -> String {
    let mut flags: Vec<&str> = if let Some(encoded) = existing_encoded {
        encoded.split('\x1f').filter(|s| !s.is_empty()).collect()
    } else if let Some(rustflags) = existing_rustflags {
        rustflags.split_ascii_whitespace().collect()
    } else {
        config_flags
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect()
    };

    let already_enabled = flags
        .windows(2)
        .any(|window| window[0] == "--cfg" && window[1] == "tokio_unstable")
        || flags.contains(&"--cfg=tokio_unstable");
    if !already_enabled {
        flags.push("--cfg");
        flags.push("tokio_unstable");
    }

    flags.join("\x1f")
}

/// Resolves the Cargo target directory used for `--runtime-hooks` builds.
///
/// Returns `explicit_target_dir` when provided; otherwise isolates artifacts
/// under `<base_target_dir>/hotlap-runtime-hooks` so normal builds are not
/// invalidated by `--cfg tokio_unstable`.
#[must_use]
pub fn resolve_runtime_hooks_target_dir(
    base_target_dir: &Path,
    explicit_target_dir: Option<&Path>,
) -> PathBuf {
    explicit_target_dir.map_or_else(
        || base_target_dir.join("hotlap-runtime-hooks"),
        Path::to_path_buf,
    )
}

fn compute_runtime_hooks_rustflags(args: &CargoRunArgs) -> String {
    let existing_encoded = std::env::var("CARGO_ENCODED_RUSTFLAGS").ok();
    let existing_rustflags = std::env::var("RUSTFLAGS").ok();
    let config_flags = if existing_encoded.is_none() && existing_rustflags.is_none() {
        let env_target = std::env::var("CARGO_BUILD_TARGET")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let target = args.target.as_deref().or(env_target.as_deref());
        let target_env_flags = target.and_then(|triple| {
            let key = format!(
                "CARGO_TARGET_{}_RUSTFLAGS",
                triple.to_ascii_uppercase().replace(['-', '.'], "_")
            );
            std::env::var(key).ok().map(|raw| {
                raw.split_ascii_whitespace()
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
        });
        let build_env_flags = std::env::var("CARGO_BUILD_RUSTFLAGS").ok().map(|raw| {
            raw.split_ascii_whitespace()
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        });
        let (file_target, file_build) = std::env::current_dir().ok().map_or((None, None), |dir| {
            crate::backends::async_runtime::collect_cargo_config_rustflags_layers(&dir, target)
        });
        // Match Cargo precedence: target env > target config > build env > build config.
        target_env_flags
            .or(file_target)
            .or(build_env_flags)
            .or(file_build)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    build_runtime_hooks_rustflags(
        existing_encoded.as_deref(),
        existing_rustflags.as_deref(),
        &config_flags,
    )
}

fn apply_runtime_hooks_build_env(
    command: CommandSpec,
    args: &CargoRunArgs,
    encoded_rustflags: &str,
) -> BackendResult<CommandSpec> {
    let (target_dir, isolated) =
        resolve_cargo_runtime_hooks_target_dir(args.manifest_path.as_deref())?;
    let target_label = if isolated {
        "isolated target dir"
    } else {
        "target dir"
    };
    eprintln!(
        "note: --runtime-hooks enabled; building with --cfg tokio_unstable in {target_label} '{}'",
        target_dir.display()
    );
    Ok(command
        .env("CARGO_ENCODED_RUSTFLAGS", encoded_rustflags)
        .args(["--target-dir".to_string(), target_dir.display().to_string()]))
}

fn resolve_cargo_runtime_hooks_target_dir(
    manifest_path: Option<&Path>,
) -> BackendResult<(PathBuf, bool)> {
    if let Some(explicit) = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return Ok((
            resolve_runtime_hooks_target_dir(&explicit, Some(&explicit)),
            false,
        ));
    }
    let mut metadata_command = MetadataCommand::new();
    metadata_command.no_deps();
    if let Some(manifest_path) = manifest_path {
        metadata_command.manifest_path(manifest_path);
    }
    let metadata = metadata_command.exec()?;
    Ok((
        resolve_runtime_hooks_target_dir(metadata.target_directory.as_std_path(), None),
        true,
    ))
}

fn build<R>(
    args: &CargoRunArgs,
    kind: &[TargetKind],
    effective_rustflags: Option<&str>,
    runner: &R,
) -> BackendResult<Vec<Artifact>>
where
    R: CommandRunner,
{
    let mut command = CommandSpec::new("cargo");

    if !args.dev && (args.bench.is_some() || args.unit_bench.is_some()) {
        command = command.args(["bench", "--no-run"]);
    } else if args.unit_test.is_some() || args.unit_bench.is_some() {
        command = command.args(["test", "--no-run"]);
    } else {
        command = command.arg("build");
    }

    if let Some(profile) = &args.profile {
        command = command.args(["--profile".to_string(), profile.clone()]);
    } else if !args.dev && args.bench.is_none() && args.unit_bench.is_none() {
        command = command.arg("--release");
    }

    if let Some(package) = &args.package {
        command = command.args(["--package".to_string(), package.clone()]);
    }

    if let Some(bin) = &args.bin {
        command = command.args(["--bin".to_string(), bin.clone()]);
    }

    if let Some(target) = &args.target {
        command = command.args(["--target".to_string(), target.clone()]);
    }

    if let Some(example) = &args.example {
        command = command.args(["--example".to_string(), example.clone()]);
    }

    if let Some(test) = &args.test {
        command = command.args(["--test".to_string(), test.clone()]);
    }

    if let Some(bench) = &args.bench {
        command = command.args(["--bench".to_string(), bench.clone()]);
    }

    if let Some(Some(unit_test)) = &args.unit_test {
        if kind
            .iter()
            .any(|kind| matches!(kind, TargetKind::Lib | TargetKind::RLib))
        {
            command = command.arg("--lib");
        } else {
            command = command.args(["--bin".to_string(), unit_test.clone()]);
        }
    }

    if let Some(Some(unit_bench)) = &args.unit_bench {
        if kind
            .iter()
            .any(|kind| matches!(kind, TargetKind::Lib | TargetKind::RLib))
        {
            command = command.arg("--lib");
        } else {
            command = command.args(["--bin".to_string(), unit_bench.clone()]);
        }
    }

    if let Some(manifest_path) = &args.manifest_path {
        command = command.args([
            "--manifest-path".to_string(),
            manifest_path.display().to_string(),
        ]);
    }

    if let Some(features) = &args.features {
        command = command.args(["--features".to_string(), features.clone()]);
    }

    if args.no_default_features {
        command = command.arg("--no-default-features");
    }

    if let Some(encoded_rustflags) = effective_rustflags {
        command = apply_runtime_hooks_build_env(command, args, encoded_rustflags)?;
    }

    command = command
        .arg("--message-format=json-render-diagnostics")
        .inherit_stderr();

    let output = runner.run(&command)?;
    if output.status_code != Some(0) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = if stderr.trim().is_empty() {
            "cargo build failed".to_string()
        } else {
            format!("cargo build failed: {stderr}")
        };
        return Err(message.into());
    }

    Message::parse_stream(&*output.stdout)
        .filter_map(|message| match message {
            Ok(Message::CompilerArtifact(artifact)) => Some(Ok(artifact)),
            Ok(_) => None,
            Err(error) => Some(Err(format!("failed to parse cargo build output: {error}"))),
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(Into::into)
}

fn selected_artifact_package<'a>(
    args: &CargoRunArgs,
    artifacts: &'a [Artifact],
) -> Option<&'a cargo_metadata::PackageId> {
    let (kind, target): (&[TargetKind], &str) = match args {
        CargoRunArgs {
            bin: Some(target), ..
        } => (&[TargetKind::Bin], target),
        CargoRunArgs {
            example: Some(target),
            ..
        } => (&[TargetKind::Example], target),
        CargoRunArgs {
            test: Some(target), ..
        } => (&[TargetKind::Test], target),
        CargoRunArgs {
            bench: Some(target),
            ..
        } => (&[TargetKind::Bench], target),
        CargoRunArgs {
            unit_test: Some(Some(target)),
            ..
        }
        | CargoRunArgs {
            unit_bench: Some(Some(target)),
            ..
        } => (
            &[TargetKind::Lib, TargetKind::RLib, TargetKind::Bin],
            target,
        ),
        _ => return None,
    };
    artifacts.iter().find_map(|artifact| {
        artifact.executable.as_deref()?;
        if artifact.target.name == target
            && artifact
                .target
                .kind
                .iter()
                .any(|artifact_kind| kind.contains(artifact_kind))
        {
            Some(&artifact.package_id)
        } else {
            None
        }
    })
}

fn workload(args: &CargoRunArgs, artifacts: &[Artifact]) -> BackendResult<Vec<String>> {
    let mut trailing_arguments = args.trailing_arguments.clone();

    if artifacts
        .iter()
        .all(|artifact| artifact.executable.is_none())
    {
        return Err("build artifacts do not contain any executable to profile".into());
    }

    let (kind, target): (&[TargetKind], &str) = match args {
        CargoRunArgs {
            bin: Some(target), ..
        } => (&[TargetKind::Bin], target),
        CargoRunArgs {
            example: Some(target),
            ..
        } => (&[TargetKind::Example], target),
        CargoRunArgs {
            test: Some(target), ..
        } => (&[TargetKind::Test], target),
        CargoRunArgs {
            bench: Some(target),
            ..
        } => (&[TargetKind::Bench], target),
        CargoRunArgs {
            unit_test: Some(Some(target)),
            ..
        } => (
            &[TargetKind::Lib, TargetKind::RLib, TargetKind::Bin],
            target,
        ),
        CargoRunArgs {
            unit_bench: Some(Some(target)),
            ..
        } => {
            trailing_arguments.push("--bench".to_string());
            (
                &[TargetKind::Lib, TargetKind::RLib, TargetKind::Bin],
                target,
            )
        }
        _ => return Err("no target for profiling".into()),
    };

    let (debug_level, binary_path) = artifacts
        .iter()
        .find_map(|artifact| {
            artifact
                .executable
                .as_deref()
                .filter(|_| {
                    artifact.target.name == *target
                        && artifact
                            .target
                            .kind
                            .iter()
                            .any(|artifact_kind| kind.contains(artifact_kind))
                })
                .map(|path| (&artifact.profile.debuginfo, path))
        })
        .ok_or_else(|| {
            let targets: Vec<_> = artifacts
                .iter()
                .map(|artifact| (&artifact.target.kind, &artifact.target.name))
                .collect();
            format!(
                "could not find desired target {:?} in the targets for this crate: {:?}",
                (kind, target),
                targets
            )
        })?;

    if !args.dev && debug_level == &ArtifactDebuginfo::None {
        eprint!(
            "{}",
            format_debuginfo_warning(debuginfo_warning_profile(args))
        );
    }

    let mut command = Vec::with_capacity(1 + trailing_arguments.len());
    command.push(binary_path.to_string());
    command.extend(trailing_arguments);
    Ok(command)
}

/// Finds the crate root used for cargo target discovery.
///
/// # Errors
///
/// Returns an error when the manifest path is invalid or no Cargo manifest can
/// be found from the current working directory upward.
pub fn find_crate_root(manifest_path: Option<&Path>) -> BackendResult<PathBuf> {
    if let Some(path) = manifest_path {
        let parent = path.parent().ok_or_else(|| {
            format!(
                "the manifest path '{}' must point to a Cargo.toml file",
                path.display()
            )
        })?;
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        Ok(parent.canonicalize().map_err(|error| {
            format!(
                "failed to canonicalize manifest parent directory '{}': {error}",
                parent.display()
            )
        })?)
    } else {
        let current_dir = std::env::current_dir()?;
        for parent in current_dir.ancestors() {
            if parent.join("Cargo.toml").exists() {
                return Ok(parent.to_path_buf());
            }
        }
        Err(format!(
            "could not find 'Cargo.toml' in '{}' or any parent directory",
            current_dir.display()
        )
        .into())
    }
}

fn debuginfo_warning_profile(args: &CargoRunArgs) -> &str {
    if let Some(profile) = args.profile.as_deref() {
        profile
    } else if args.bench.is_some() || args.unit_bench.is_some() {
        "bench"
    } else {
        "release"
    }
}

fn format_debuginfo_warning(profile: &str) -> String {
    let env_profile = profile.replace('-', "_").to_ascii_uppercase();
    format!(
        "\nWARNING: profiling without debuginfo. Enable symbol information by adding the following lines to Cargo.toml:\n\n[profile.{profile}]\ndebug = true\n\nOr set this environment variable:\n\nCARGO_PROFILE_{env_profile}_DEBUG=true\n\n"
    )
}

fn find_unique_target(
    kind: &[TargetKind],
    package: Option<&str>,
    manifest_path: Option<&Path>,
    target_name: Option<&str>,
) -> BackendResult<BinaryTarget> {
    let mut metadata_command = MetadataCommand::new();
    metadata_command.no_deps();
    if let Some(manifest_path) = manifest_path {
        metadata_command.manifest_path(manifest_path);
    }

    let crate_root = find_crate_root(manifest_path)?;

    let mut packages = metadata_command
        .exec()?
        .packages
        .into_iter()
        .filter(|package_metadata| {
            if let Some(package) = package {
                package == package_metadata.name.as_str()
            } else {
                // cargo metadata reports manifest paths as given, which can
                // disagree with the canonicalized crate root through symlinks
                // (macOS /var -> /private/var).
                let manifest_path = package_metadata.manifest_path.as_std_path();
                manifest_path
                    .canonicalize()
                    .as_deref()
                    .unwrap_or(manifest_path)
                    .starts_with(&crate_root)
            }
        })
        .peekable();

    if packages.peek().is_none() {
        return Err(match package {
            Some(package) => format!("workspace has no package named {package}"),
            None => format!(
                "failed to find any package in '{}' or below",
                crate_root.display()
            ),
        }
        .into());
    }

    let mut package_count = 0usize;
    let mut selected_default_run = false;

    let mut targets: Vec<_> = packages
        .flat_map(|package_metadata| {
            let Package {
                targets,
                name,
                default_run,
                ..
            } = package_metadata;
            package_count += 1;
            let use_default_run = target_name.is_none() && kind == [TargetKind::Bin];
            if use_default_run && default_run.is_some() {
                selected_default_run = true;
            }
            targets.into_iter().filter_map(move |target| {
                if !target.kind.iter().any(|candidate| kind.contains(candidate)) {
                    return None;
                }

                if use_default_run {
                    match &default_run {
                        Some(default_run) if default_run != &target.name => return None,
                        _ => {}
                    }
                }

                match target_name {
                    Some(target_name) if target_name != target.name => return None,
                    _ => {}
                }

                Some(BinaryTarget {
                    package: name.to_string(),
                    target: target.name,
                    kind: target.kind,
                })
            })
        })
        .collect();

    match targets.as_slice() {
        [_] => {
            let target = targets.remove(0);
            if package_count != 1 || !selected_default_run {
                eprintln!("automatically selected {target} as it is the only valid target");
            }
            Ok(target)
        }
        [] => Err(
            "crate has no automatically selectable target:\nHint: try passing `--example <example>` or similar to choose a binary".into(),
        ),
        _ => Err(format!(
            "several possible targets found: {targets:#?}, please pass an explicit target."
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    use serde_json::json;
    use tempfile::tempdir;

    use crate::process::{CommandOutput, CommandRunner};

    #[test]
    fn normalizes_direct_binary_invocation_to_cargo_shape() {
        let cli =
            CargoCli::parse_from(normalize_cargo_args(["cargo-hotlap", "cpu", "--", "--tui"]));

        let CargoCommand::Hotlap { command } = cli.command;
        let CargoHotlapCommand::Cpu(args) = command else {
            panic!("expected cpu command");
        };
        assert_eq!(args.trailing_arguments, vec!["--tui"]);
    }

    #[test]
    fn parses_cargo_style_cpu_invocation_with_profile_options() {
        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo",
            "hotlap",
            "--profile",
            "profiling",
            "cpu",
            "--frequency",
            "199",
            "--event",
            "task-clock",
            "--call-graph",
            "fp",
            "--",
            "--tui",
        ]));

        let CargoCommand::Hotlap { command } = cli.command;
        let CargoHotlapCommand::Cpu(args) = command else {
            panic!("expected cpu command");
        };
        assert_eq!(args.profile.as_deref(), Some("profiling"));
        assert_eq!(args.frequency, 199);
        assert_eq!(args.event, PerfEvent::TaskClock);
        assert_eq!(args.call_graph, PerfCallGraph::Fp);
        assert_eq!(args.trailing_arguments, vec!["--tui"]);
    }

    #[test]
    fn parses_leading_manifest_path_before_profile_kind() {
        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo",
            "hotlap",
            "--manifest-path",
            "demo/Cargo.toml",
            "memory",
            "--",
            "--tui",
        ]));

        let CargoCommand::Hotlap { command } = cli.command;
        let CargoHotlapCommand::Memory(args) = command else {
            panic!("expected memory command");
        };
        assert_eq!(args.manifest_path, Some(PathBuf::from("demo/Cargo.toml")));
        assert_eq!(args.trailing_arguments, vec!["--tui"]);
    }

    #[test]
    fn resolves_unique_bin_and_forwards_trailing_arguments() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        let manifest_path = root.path().join("Cargo.toml");
        let executable = root.path().join("target/release/demo");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "demo",
            "bin",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
            "--",
            "--tui",
        ]));

        let invocation = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("profile invocation");

        assert_eq!(invocation.kind, ProfileKind::Cpu);
        assert_eq!(
            invocation.command,
            vec![executable.display().to_string(), "--tui".to_string()]
        );
        assert_eq!(
            runner.commands()[0].args,
            vec![
                "build".to_string(),
                "--release".to_string(),
                "--package".to_string(),
                "demo".to_string(),
                "--bin".to_string(),
                "demo".to_string(),
                "--manifest-path".to_string(),
                manifest_path.display().to_string(),
                "--message-format=json-render-diagnostics".to_string(),
            ]
        );
        assert!(runner.commands()[0].inherit_stderr);
    }

    #[test]
    fn resolves_manifest_path_through_symlinked_crate_root() {
        let root = tempdir().expect("tempdir");
        let real_root = root.path().join("real");
        write_basic_package(&real_root, "demo");
        let linked_root = root.path().join("linked");
        std::os::unix::fs::symlink(&real_root, &linked_root).expect("symlink crate root");
        let manifest_path = linked_root.join("Cargo.toml");
        let executable = real_root.join("target/release/demo");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "demo",
            "bin",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let invocation = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("profile invocation");

        assert_eq!(invocation.command, vec![executable.display().to_string()]);
        assert_eq!(invocation.out, Some(root.path().join("profile-run")));
    }

    #[test]
    fn auto_selects_default_run_target() {
        let root = tempdir().expect("tempdir");
        write_default_run_package(root.path(), "demo", "viewer", &["worker"]);
        let manifest_path = root.path().join("Cargo.toml");
        let executable = root.path().join("target/release/viewer");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "viewer",
            "bin",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let invocation = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("profile invocation");

        assert_eq!(invocation.command, vec![executable.display().to_string()]);
        assert_eq!(
            runner.commands()[0].args,
            vec![
                "build".to_string(),
                "--release".to_string(),
                "--package".to_string(),
                "demo".to_string(),
                "--bin".to_string(),
                "viewer".to_string(),
                "--manifest-path".to_string(),
                manifest_path.display().to_string(),
                "--message-format=json-render-diagnostics".to_string(),
            ]
        );
        assert!(runner.commands()[0].inherit_stderr);
    }

    #[test]
    fn default_run_does_not_hide_library_tests_or_explicit_bins() {
        let root = tempdir().unwrap();
        write_default_run_package(root.path(), "demo", "viewer", &["worker"]);
        std::fs::write(root.path().join("src/lib.rs"), "pub fn library() {}\n").unwrap();
        let manifest = root.path().join("Cargo.toml");
        let library = find_unique_target(&[TargetKind::Lib], None, Some(&manifest), None)
            .expect("library test target despite default-run");
        assert_eq!(library.target, "demo");
        let binary = find_unique_target(&[TargetKind::Bin], None, Some(&manifest), Some("worker"))
            .expect("explicit binary despite default-run");
        assert_eq!(binary.target, "worker");
    }

    #[test]
    fn uses_explicit_profile_instead_of_release() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        let manifest_path = root.path().join("Cargo.toml");
        let executable = root.path().join("target/profiling/demo");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "demo",
            "bin",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
            "--profile",
            "profiling",
        ]));

        cli.command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("profile invocation");

        assert!(runner.commands()[0].args.contains(&"--profile".to_string()));
        assert!(runner.commands()[0].args.contains(&"profiling".to_string()));
        assert!(!runner.commands()[0].args.contains(&"--release".to_string()));
        assert!(runner.commands()[0].inherit_stderr);
    }

    #[test]
    fn forwards_example_and_feature_flags_to_cargo_build() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        std::fs::create_dir_all(root.path().join("examples")).expect("examples dir");
        std::fs::write(
            root.path().join("examples").join("sample.rs"),
            "fn main() {}\n",
        )
        .expect("example source");
        let manifest_path = root.path().join("Cargo.toml");
        let executable = root.path().join("target/release/examples/sample");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "sample",
            "example",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
            "--example",
            "sample",
            "--features",
            "tui,profiling",
            "--no-default-features",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--",
            "--tui",
        ]));

        let invocation = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("profile invocation");

        assert_eq!(
            invocation.command,
            vec![executable.display().to_string(), "--tui".to_string()]
        );
        assert_eq!(
            runner.commands()[0].args,
            vec![
                "build".to_string(),
                "--release".to_string(),
                "--target".to_string(),
                "x86_64-unknown-linux-gnu".to_string(),
                "--example".to_string(),
                "sample".to_string(),
                "--manifest-path".to_string(),
                manifest_path.display().to_string(),
                "--features".to_string(),
                "tui,profiling".to_string(),
                "--no-default-features".to_string(),
                "--message-format=json-render-diagnostics".to_string(),
            ]
        );
        assert!(runner.commands()[0].inherit_stderr);
    }

    #[test]
    fn rejects_ambiguous_automatic_target_selection() {
        let root = tempdir().expect("tempdir");
        write_multi_bin_package(root.path(), "demo", &["alpha", "beta"]);
        let manifest_path = root.path().join("Cargo.toml");
        let runner = CargoBuildRunner::successful(Vec::new());

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let error = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect_err("ambiguous target should fail");

        assert!(error.to_string().contains("several possible targets found"));
        assert_eq!(runner.commands(), [] as [crate::process::CommandSpec; 0]);
    }

    #[test]
    fn reports_cargo_build_failure_with_stderr() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        let manifest_path = root.path().join("Cargo.toml");
        let runner = CargoBuildRunner::failing(b"compile failed\n".to_vec());

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let error = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect_err("cargo build should fail");

        assert_eq!(error.to_string(), "cargo build failed: compile failed\n");
        assert_eq!(runner.commands().len(), 1);
    }

    #[test]
    fn find_crate_root_handles_bare_manifest_path() {
        let root = find_crate_root(Some(Path::new("Cargo.toml"))).expect("bare Cargo.toml root");
        let expected = std::env::current_dir()
            .expect("cwd")
            .canonicalize()
            .expect("canonical cwd");
        assert_eq!(root, expected);
    }

    #[test]
    fn features_short_flag_uses_capital_f_and_rejects_lowercase_f() {
        let cli = CargoCli::try_parse_from(normalize_cargo_args([
            "cargo",
            "hotlap",
            "-F",
            "alpha,beta",
            "cpu",
            "--",
            "--tui",
        ]))
        .expect("-F should be accepted and reordered");
        let CargoCommand::Hotlap {
            command: CargoHotlapCommand::Cpu(args),
        } = cli.command
        else {
            panic!("expected cpu command");
        };
        assert_eq!(args.features.as_deref(), Some("alpha,beta"));
        assert_eq!(args.trailing_arguments, vec!["--tui"]);

        assert!(
            CargoCli::try_parse_from(normalize_cargo_args(
                ["cargo-hotlap", "cpu", "-f", "alpha",]
            ))
            .is_err(),
            "-f must not be accepted as --features"
        );
    }

    #[test]
    fn dev_unit_bench_uses_cargo_test_no_run() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        std::fs::write(root.path().join("src/lib.rs"), "pub fn work() {}\n").expect("lib.rs");
        let manifest_path = root.path().join("Cargo.toml");
        let executable = root.path().join("target/debug/deps/demo-1234");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "demo",
            "lib",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--dev",
            "--unit-bench",
            "--unit-test-kind",
            "lib",
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let invocation = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("dev unit bench invocation");

        assert_eq!(
            runner.commands()[0].args,
            vec![
                "test".to_string(),
                "--no-run".to_string(),
                "--package".to_string(),
                "demo".to_string(),
                "--lib".to_string(),
                "--manifest-path".to_string(),
                manifest_path.display().to_string(),
                "--message-format=json-render-diagnostics".to_string(),
            ]
        );
        assert_eq!(
            invocation.command,
            vec![executable.display().to_string(), "--bench".to_string()]
        );
    }

    #[test]
    fn forwards_duration_secs_to_profile_invocation() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        let manifest_path = root.path().join("Cargo.toml");
        let executable = root.path().join("target/release/demo");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages(
            &manifest_path,
            "demo",
            "bin",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
            "--duration-secs",
            "42",
        ]));
        let invocation = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("profile invocation");
        assert_eq!(invocation.duration_secs, 42);

        let default_cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));
        let default_invocation = default_cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect("default profile invocation");
        assert_eq!(
            default_invocation.duration_secs,
            crate::cli::DEFAULT_PROFILE_DURATION_SECS
        );
    }

    #[test]
    fn debuginfo_warning_uses_actual_profile_and_upper_snake_env_var() {
        let custom = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--profile",
            "my-profiling",
        ]));
        let CargoCommand::Hotlap {
            command: CargoHotlapCommand::Cpu(custom_args),
        } = custom.command
        else {
            panic!("expected cpu command");
        };
        assert_eq!(debuginfo_warning_profile(&custom_args), "my-profiling");
        let warning = format_debuginfo_warning(debuginfo_warning_profile(&custom_args));
        assert!(warning.contains("[profile.my-profiling]"), "{warning}");
        assert!(
            warning.contains("CARGO_PROFILE_MY_PROFILING_DEBUG=true"),
            "{warning}"
        );

        let bench = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--bench",
            "throughput",
        ]));
        let CargoCommand::Hotlap {
            command: CargoHotlapCommand::Cpu(bench_args),
        } = bench.command
        else {
            panic!("expected cpu command");
        };
        assert_eq!(debuginfo_warning_profile(&bench_args), "bench");

        let test = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--test",
            "integration",
        ]));
        let CargoCommand::Hotlap {
            command: CargoHotlapCommand::Cpu(test_args),
        } = test.command
        else {
            panic!("expected cpu command");
        };
        assert_eq!(debuginfo_warning_profile(&test_args), "release");
    }

    #[test]
    fn failed_target_selection_preserves_existing_artifacts() {
        let root = tempdir().expect("tempdir");
        write_multi_bin_package(root.path(), "demo", &["alpha", "beta"]);
        let manifest_path = root.path().join("Cargo.toml");
        let out_dir = root.path().join("profile-run");
        std::fs::create_dir(&out_dir).expect("out dir");
        std::fs::write(out_dir.join("run.json"), "old success").expect("old run.json");
        let runner = CargoBuildRunner::successful(Vec::new());

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            out_dir.to_str().expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let _error = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect_err("ambiguous target should fail");

        assert_eq!(
            std::fs::read_to_string(out_dir.join("run.json")).expect("preserved run.json"),
            "old success"
        );
    }

    #[test]
    fn reports_missing_executable_artifact() {
        let root = tempdir().expect("tempdir");
        write_basic_package(root.path(), "demo");
        let manifest_path = root.path().join("Cargo.toml");
        let runner = CargoBuildRunner::successful(cargo_artifact_messages_without_executable(
            &manifest_path,
            "demo",
            "bin",
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "cpu",
            "--out",
            root.path()
                .join("profile-run")
                .to_str()
                .expect("utf8 output"),
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
        ]));

        let error = cli
            .command
            .hotlap_command()
            .into_profile_invocation(&runner)
            .expect_err("missing executable should fail");

        assert_eq!(
            error.to_string(),
            "build artifacts do not contain any executable to profile"
        );
    }

    #[test]
    fn cargo_memory_command_runs_end_to_end() {
        let root = tempdir().expect("tempdir");
        let workspace = root.path().join("workspace");
        write_basic_package(&workspace, "demo");
        let manifest_path = workspace.join("Cargo.toml");
        let executable = workspace.join("target/release/demo");
        let out_dir = root.path().join("memory-run");
        let runner = CargoMemoryRunner::new(cargo_artifact_messages(
            &manifest_path,
            "demo",
            "bin",
            &executable,
            2,
        ));

        let cli = CargoCli::parse_from(normalize_cargo_args([
            "cargo-hotlap",
            "memory",
            "--manifest-path",
            manifest_path.to_str().expect("utf8 path"),
            "--out",
            out_dir.to_str().expect("utf8 path"),
            "--",
            "--serve",
        ]));

        crate::run_parsed_cargo_cli_with_runner_on_platform(cli, &runner, "linux")
            .expect("run cargo memory command");

        assert_eq!(
            std::fs::read_to_string(out_dir.join("command.txt")).expect("command.txt"),
            format!("{} --serve\n", executable.display())
        );
        let run_json = std::fs::read_to_string(out_dir.join("run.json")).expect("run.json");
        assert!(run_json.contains("\"actual_backend\": \"heaptrack\""));
        let summary_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out_dir.join("summary.json")).unwrap())
                .expect("summary json");
        assert_eq!(summary_json["total_allocations"], 42);
        assert_eq!(summary_json["peak_heap_bytes"], 1024);
        assert_eq!(
            runner.programs(),
            vec![
                "cargo".to_string(),
                "heaptrack".to_string(),
                "heaptrack_print".to_string(),
            ]
        );
        assert!(runner.commands().iter().any(|command| {
            command.program == "heaptrack"
                && command.args
                    == vec![
                        "--record-only".to_string(),
                        "-o".to_string(),
                        out_dir.join("profile.raw.heaptrack").display().to_string(),
                        executable.display().to_string(),
                        "--serve".to_string(),
                    ]
        }));
    }

    struct CargoBuildRunner {
        commands: Mutex<Vec<CommandSpec>>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        status_code: i32,
    }

    impl CargoBuildRunner {
        fn successful(stdout: Vec<u8>) -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
                stdout,
                stderr: Vec::new(),
                status_code: 0,
            }
        }

        fn failing(stderr: Vec<u8>) -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
                stdout: Vec::new(),
                stderr,
                status_code: 101,
            }
        }

        fn commands(&self) -> Vec<CommandSpec> {
            self.commands.lock().expect("commands lock").clone()
        }
    }

    impl CommandRunner for CargoBuildRunner {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            self.commands
                .lock()
                .expect("commands lock")
                .push(command.clone());
            Ok(CommandOutput {
                status_code: Some(self.status_code),
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
            })
        }
    }

    struct CargoMemoryRunner {
        commands: Mutex<Vec<CommandSpec>>,
        stdout: Vec<u8>,
    }

    impl CargoMemoryRunner {
        fn new(stdout: Vec<u8>) -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
                stdout,
            }
        }

        fn commands(&self) -> Vec<CommandSpec> {
            self.commands.lock().expect("commands lock").clone()
        }

        fn programs(&self) -> Vec<String> {
            self.commands()
                .into_iter()
                .map(|command| command.program)
                .collect()
        }
    }

    impl CommandRunner for CargoMemoryRunner {
        fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
            self.commands
                .lock()
                .expect("commands lock")
                .push(command.clone());
            match command.program.as_str() {
                "cargo" => Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: self.stdout.clone(),
                    stderr: Vec::new(),
                }),
                "heaptrack" => {
                    let output_prefix = command
                        .args
                        .windows(2)
                        .find(|window| window[0] == "-o")
                        .map(|window| window[1].as_str())
                        .expect("heaptrack output prefix");
                    std::fs::write(output_prefix, b"raw heaptrack bytes")?;
                    Ok(CommandOutput {
                        status_code: Some(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                }
                "heaptrack_print" => Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: b"total allocations: 42\npeak heap memory consumption: 1024 bytes\n"
                        .to_vec(),
                    stderr: Vec::new(),
                }),
                program => panic!("unexpected command: {program}"),
            }
        }
    }

    fn write_basic_package(root: &Path, name: &str) {
        std::fs::create_dir_all(root.join("src")).expect("src dir");
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .expect("Cargo.toml");
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
    }

    fn write_default_run_package(root: &Path, name: &str, default_run: &str, bins: &[&str]) {
        std::fs::create_dir_all(root.join("src/bin")).expect("src/bin dir");
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\ndefault-run = \"{default_run}\"\n"
            ),
        )
        .expect("Cargo.toml");
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
        std::fs::write(
            root.join("src/bin").join(format!("{default_run}.rs")),
            "fn main() {}\n",
        )
        .expect("default-run source");
        for bin in bins {
            std::fs::write(
                root.join("src/bin").join(format!("{bin}.rs")),
                "fn main() {}\n",
            )
            .expect("bin source");
        }
    }

    fn write_multi_bin_package(root: &Path, name: &str, bins: &[&str]) {
        std::fs::create_dir_all(root.join("src/bin")).expect("src/bin dir");
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .expect("Cargo.toml");
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("main.rs");
        for bin in bins {
            std::fs::write(
                root.join("src/bin").join(format!("{bin}.rs")),
                "fn main() {}\n",
            )
            .expect("bin source");
        }
    }

    fn cargo_artifact_messages(
        manifest_path: &Path,
        target_name: &str,
        kind: &str,
        executable: &Path,
        debuginfo: u32,
    ) -> Vec<u8> {
        let manifest_parent = manifest_path.parent().expect("manifest parent");
        let artifact = json!({
            "reason": "compiler-artifact",
            "package_id": format!("path+file://{}#{}@0.1.0", manifest_parent.display(), target_name),
            "manifest_path": manifest_path,
            "target": {
                "kind": [kind],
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
                "debuginfo": debuginfo,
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
        format!("{artifact}\n{build_finished}\n").into_bytes()
    }

    fn cargo_artifact_messages_without_executable(
        manifest_path: &Path,
        target_name: &str,
        kind: &str,
    ) -> Vec<u8> {
        let manifest_parent = manifest_path.parent().expect("manifest parent");
        let artifact = json!({
            "reason": "compiler-artifact",
            "package_id": format!("path+file://{}#{}@0.1.0", manifest_parent.display(), target_name),
            "manifest_path": manifest_path,
            "target": {
                "kind": [kind],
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
            "filenames": [],
            "executable": serde_json::Value::Null,
            "fresh": false
        });
        let build_finished = json!({
            "reason": "build-finished",
            "success": true
        });
        format!("{artifact}\n{build_finished}\n").into_bytes()
    }
}
