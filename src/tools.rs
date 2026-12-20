use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use crate::process::{CommandRunner, CommandSpec};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    NixManaged,
    AppleProvided,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSource {
    Path,
    InDevenv,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub kind: ToolKind,
}

impl ToolSpec {
    #[must_use]
    pub const fn nix_managed(name: &'static str) -> Self {
        Self {
            name,
            kind: ToolKind::NixManaged,
        }
    }

    #[must_use]
    pub const fn nix_utility(name: &'static str, _nix_package: &'static str) -> Self {
        Self::nix_managed(name)
    }

    #[must_use]
    pub const fn apple_provided(name: &'static str) -> Self {
        Self {
            name,
            kind: ToolKind::AppleProvided,
        }
    }

    fn probe_command(self, program: &str) -> CommandSpec {
        match self.name {
            "leaks" | "malloc_history" => CommandSpec::new(program).arg("-help"),
            "xctrace" => CommandSpec::new(program).arg("version"),
            "inferno-flamegraph" | "inferno-collapse-perf" => {
                CommandSpec::new(program).arg("--help")
            }
            _ => CommandSpec::new(program).arg("--version"),
        }
    }

    fn probe_succeeded(self, output: &crate::process::CommandOutput) -> bool {
        // malloc_history prints its usage and exits 255 when asked for help.
        output.status_code == Some(0)
            || (self.name == "malloc_history"
                && output.status_code == Some(255)
                && [&output.stdout, &output.stderr]
                    .iter()
                    .any(|bytes| String::from_utf8_lossy(bytes).contains("Usage: malloc_history")))
    }

    fn accepts_probe_output(self, probe_output: Option<&str>) -> bool {
        match self.name {
            "xctrace" => probe_output.is_none_or(|line| {
                let lowered = line.to_ascii_lowercase();
                !lowered.contains("xcode")
                    && !lowered.contains("developer directory")
                    && !lowered.contains("unable to find utility")
            }),
            _ => true,
        }
    }

    fn reported_version(self, stdout: &[u8], stderr: &[u8]) -> Option<String> {
        match self.name {
            "inferno-flamegraph" | "inferno-collapse-perf" | "leaks" | "malloc_history" => None,
            _ => first_output_line(stdout, stderr),
        }
    }

    fn missing_tool_error(self) -> String {
        if self.name == "hotlap-addr2line" {
            return "the optional GNU backend requires hotlap-addr2line; install the repository's .#hotlap-addr2line package, or use the default --symbolizer rust-addr2line".to_owned();
        }
        if matches!(self.name, "leaks" | "malloc_history") {
            return format!(
                "{} is required for macOS heap profiling. Check /usr/bin on PATH",
                self.name
            );
        }
        match self.kind {
            ToolKind::AppleProvided => format!(
                "{name} is required on macOS; install Xcode and select its developer directory with xcode-select",
                name = self.name
            ),
            ToolKind::NixManaged => format!(
                "{name} is required but was not found on PATH; install the matching profiler package using your OS package manager",
                name = self.name
            ),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct ToolVersion {
    pub name: String,
    pub path: Option<String>,
    pub source: Option<ToolSource>,
    pub version: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedTool {
    pub name: String,
    pub path: String,
    pub source: ToolSource,
    pub version: Option<String>,
    pub launch_program: String,
    pub launch_args: Vec<String>,
}

impl ResolvedTool {
    #[must_use]
    pub fn bare(tool: &ToolSpec) -> Self {
        Self {
            name: tool.name.to_string(),
            path: tool.name.to_string(),
            source: ToolSource::Path,
            version: None,
            launch_program: tool.name.to_string(),
            launch_args: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolverContext {
    platform: String,
    cwd: PathBuf,
    path: Option<OsString>,
    in_devenv: bool,
}

impl ResolverContext {
    #[must_use]
    pub fn from_env(platform: &str) -> Self {
        Self {
            platform: platform.to_string(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            path: std::env::var_os("PATH"),
            in_devenv: std::env::var_os("DEVENV_ROOT").is_some(),
        }
    }

    #[must_use]
    pub fn for_tests(
        platform: &str,
        cwd: impl Into<PathBuf>,
        path: Option<OsString>,
        in_devenv: bool,
    ) -> Self {
        Self {
            platform: platform.to_string(),
            cwd: cwd.into(),
            path,
            in_devenv,
        }
    }
}

pub struct SystemToolResolver<R> {
    runner: R,
    context: ResolverContext,
    cache: BTreeMap<&'static str, ResolvedTool>,
}

impl<R> SystemToolResolver<R> {
    #[must_use]
    pub fn new(runner: R, context: ResolverContext) -> Self {
        Self {
            runner,
            context,
            cache: BTreeMap::new(),
        }
    }
}

impl<R> SystemToolResolver<R>
where
    R: CommandRunner,
{
    /// Resolves an external tool to a concrete executable path.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when probing the environment fails or when no
    /// supported tool path can be found.
    pub fn resolve(&mut self, tool: &ToolSpec) -> std::io::Result<ResolvedTool> {
        if let Some(resolved) = self.cache.get(tool.name) {
            return Ok(resolved.clone());
        }

        let mut attempts = Vec::new();
        let resolved = self
            .resolve_from_path(tool, self.context.in_devenv, &mut attempts)
            .ok_or_else(|| resolution_error(tool, &attempts, &self.context.cwd))?;
        self.cache.insert(tool.name, resolved.clone());
        Ok(resolved)
    }

    fn resolve_from_path(
        &self,
        tool: &ToolSpec,
        in_devenv: bool,
        attempts: &mut Vec<String>,
    ) -> Option<ResolvedTool> {
        let Some(path) = find_executable_on_path(tool.name, self.context.path.as_deref()) else {
            attempts.push(format!(
                "{}: not found",
                if in_devenv {
                    "PATH (inside current devenv shell)"
                } else {
                    "PATH"
                }
            ));
            return None;
        };
        match self.probe_tool_version(tool, &path.to_string_lossy()) {
            Ok(version) => {
                let path = path.to_string_lossy().into_owned();
                attempts.push(format!(
                    "{}: found {}",
                    if in_devenv {
                        "PATH (inside current devenv shell)"
                    } else {
                        "PATH"
                    },
                    path
                ));
                Some(ResolvedTool {
                    name: tool.name.to_string(),
                    path: path.clone(),
                    source: if in_devenv {
                        ToolSource::InDevenv
                    } else {
                        ToolSource::Path
                    },
                    version,
                    launch_program: path,
                    launch_args: Vec::new(),
                })
            }
            Err(error) => {
                attempts.push(format!(
                    "{}: found {} but probe failed: {}",
                    if in_devenv {
                        "PATH (inside current devenv shell)"
                    } else {
                        "PATH"
                    },
                    path.display(),
                    error
                ));
                None
            }
        }
    }

    fn probe_tool_version(
        &self,
        tool: &ToolSpec,
        program: &str,
    ) -> std::io::Result<Option<String>> {
        let output = self.runner.run(&tool.probe_command(program))?;
        if !tool.probe_succeeded(&output) {
            return Err(command_probe_error(
                &format!("{program} probe failed"),
                &output,
            ));
        }
        let probe_output = first_output_line(&output.stdout, &output.stderr);
        if !tool.accepts_probe_output(probe_output.as_deref()) {
            return Err(probe_output_error(&format!(
                "{program} probe returned unusable output"
            )));
        }
        Ok(tool.reported_version(&output.stdout, &output.stderr))
    }
}

#[must_use]
pub fn required_tools(platform: &str) -> Vec<ToolSpec> {
    match platform {
        "linux" => LINUX_TOOLS.to_vec(),
        "macos" => MACOS_TOOLS.to_vec(),
        _ => COMMON_TOOLS.to_vec(),
    }
}

pub fn collect_tool_versions<R>(runner: &R, tools: &[ToolSpec]) -> Vec<ToolVersion>
where
    R: CommandRunner,
{
    tools
        .iter()
        .map(|tool| collect_tool_version(runner, tool))
        .collect()
}

/// Resolves all required tools up front and returns version metadata.
///
/// # Errors
///
/// Returns an I/O error as soon as any required tool cannot be resolved.
pub fn resolve_required_tools<R>(
    runner: &R,
    tools: &[ToolSpec],
) -> std::io::Result<Vec<ToolVersion>>
where
    R: CommandRunner,
{
    tools
        .iter()
        .map(|tool| {
            let resolved = runner.resolve_tool(tool)?;
            Ok(ToolVersion {
                name: resolved.name,
                path: Some(resolved.path),
                source: Some(resolved.source),
                version: resolved.version,
                error: None,
            })
        })
        .collect()
}

fn collect_tool_version<R>(runner: &R, tool: &ToolSpec) -> ToolVersion
where
    R: CommandRunner,
{
    let resolved = match runner.resolve_tool(tool) {
        Ok(resolved) => resolved,
        Err(error) => {
            return ToolVersion {
                name: tool.name.to_string(),
                path: None,
                source: None,
                version: None,
                error: Some(error.to_string()),
            };
        }
    };
    if resolved.version.is_some() || runner.probes_on_resolve() {
        return ToolVersion {
            name: resolved.name,
            path: Some(resolved.path),
            source: Some(resolved.source),
            version: resolved.version,
            error: None,
        };
    }
    let probe = tool.probe_command(&resolved.path);
    let output = runner.run(&probe);
    match output {
        Ok(output) if tool.probe_succeeded(&output) => ToolVersion {
            name: tool.name.to_string(),
            path: Some(resolved.path),
            source: Some(resolved.source),
            version: tool.reported_version(&output.stdout, &output.stderr),
            error: None,
        },
        Ok(output) => {
            let flag = probe.args.join(" ");
            ToolVersion {
                name: tool.name.to_string(),
                path: Some(resolved.path),
                source: Some(resolved.source),
                version: None,
                error: Some(format!("{flag} exited with {:?}", output.status_code)),
            }
        }
        Err(error) => ToolVersion {
            name: tool.name.to_string(),
            path: Some(resolved.path),
            source: Some(resolved.source),
            version: None,
            error: Some(error.to_string()),
        },
    }
}

fn first_output_line(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .chain(String::from_utf8_lossy(stderr).lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

fn last_output_line(output: &[u8]) -> Option<String> {
    String::from_utf8_lossy(output)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

fn probe_detail(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let stderr_lines = String::from_utf8_lossy(stderr);
    stderr_lines
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("error:"))
        .map(ToOwned::to_owned)
        .or_else(|| last_output_line(stderr))
        .or_else(|| last_output_line(stdout))
}

fn command_probe_error(context: &str, output: &crate::process::CommandOutput) -> std::io::Error {
    let detail = probe_detail(&output.stdout, &output.stderr)
        .unwrap_or_else(|| format!("exit status {:?}", output.status_code));
    std::io::Error::other(format!("{context}: {detail}"))
}

fn probe_output_error(context: &str) -> std::io::Error {
    std::io::Error::other(context.to_string())
}

fn resolution_error(tool: &ToolSpec, attempts: &[String], cwd: &Path) -> std::io::Error {
    let mut message = tool.missing_tool_error();
    message.push_str("\nResolution attempts:");
    for attempt in attempts {
        message.push_str("\n- ");
        message.push_str(attempt);
    }
    if attempts.is_empty() {
        message.push_str("\n- no supported resolution sources were available");
    }
    if tool.name == "hotlap-addr2line" {
        message.push_str("\nNext step: from the repository, run `nix profile install .#hotlap-addr2line`, or keep --symbolizer rust-addr2line.");
    } else if tool.kind == ToolKind::NixManaged {
        let _ = write!(
            message,
            "\nNext step: install `{}` using your OS package manager (project {}).",
            tool.name,
            cwd.display()
        );
    }
    std::io::Error::other(message)
}

const fn nix_tool(name: &'static str) -> ToolSpec {
    ToolSpec::nix_managed(name)
}

const fn nix_utility(name: &'static str, package: &'static str) -> ToolSpec {
    ToolSpec::nix_utility(name, package)
}

pub const INFERNO_FLAMEGRAPH: ToolSpec = nix_utility("inferno-flamegraph", "inferno");
pub const INFERNO_COLLAPSE_PERF: ToolSpec = nix_utility("inferno-collapse-perf", "inferno");
pub const TOKIO_CONSOLE: ToolSpec = nix_utility("tokio-console", "tokio-console");
pub const ADDR2LINE: ToolSpec = nix_utility("addr2line", "binutils");
pub const HOTLAP_ADDR2LINE: ToolSpec = nix_tool("hotlap-addr2line");
pub const PERF: ToolSpec = nix_tool("perf");
pub const HEAPTRACK: ToolSpec = nix_utility("heaptrack", "heaptrack");
pub const HEAPTRACK_PRINT: ToolSpec = nix_utility("heaptrack_print", "heaptrack");
pub const STRACE: ToolSpec = nix_tool("strace");
pub const BPFTRACE: ToolSpec = nix_tool("bpftrace");
pub const VALGRIND: ToolSpec = nix_tool("valgrind");
pub const LEAKS: ToolSpec = ToolSpec::apple_provided("leaks");
pub const MALLOC_HISTORY: ToolSpec = ToolSpec::apple_provided("malloc_history");
pub const XCTRACE: ToolSpec = ToolSpec::apple_provided("xctrace");

const COMMON_TOOLS: &[ToolSpec] = &[INFERNO_FLAMEGRAPH, INFERNO_COLLAPSE_PERF, ADDR2LINE];

const LINUX_TOOLS: &[ToolSpec] = &[
    INFERNO_FLAMEGRAPH,
    INFERNO_COLLAPSE_PERF,
    ADDR2LINE,
    PERF,
    HEAPTRACK,
    HEAPTRACK_PRINT,
    STRACE,
    BPFTRACE,
];

const MACOS_TOOLS: &[ToolSpec] = &[
    INFERNO_FLAMEGRAPH,
    INFERNO_COLLAPSE_PERF,
    ADDR2LINE,
    XCTRACE,
    LEAKS,
    MALLOC_HISTORY,
];

#[must_use]
pub fn tool_spec_named(name: &str) -> Option<ToolSpec> {
    match name {
        "inferno-flamegraph" => Some(INFERNO_FLAMEGRAPH),
        "inferno-collapse-perf" => Some(INFERNO_COLLAPSE_PERF),
        "tokio-console" => Some(TOKIO_CONSOLE),
        "addr2line" => Some(ADDR2LINE),
        "hotlap-addr2line" => Some(HOTLAP_ADDR2LINE),
        "perf" => Some(PERF),
        "heaptrack" => Some(HEAPTRACK),
        "heaptrack_print" => Some(HEAPTRACK_PRINT),
        "strace" => Some(STRACE),
        "bpftrace" => Some(BPFTRACE),
        "valgrind" => Some(VALGRIND),
        "xctrace" => Some(XCTRACE),
        "leaks" => Some(LEAKS),
        "malloc_history" => Some(MALLOC_HISTORY),
        _ => None,
    }
}

#[must_use]
pub fn find_executable_on_path(name: &str, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    std::env::split_paths(path_var)
        .map(|directory| directory.join(name))
        .find(|candidate| {
            let Ok(metadata) = candidate.metadata() else {
                return false;
            };
            if !metadata.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt as _;
                let Ok(path) = std::ffi::CString::new(candidate.as_os_str().as_bytes()) else {
                    return false;
                };
                // exec uses effective credentials, including owner/group and
                // ACL rules; any execute bit alone does not imply permission.
                // SAFETY: `path` is a valid NUL-terminated CString that outlives
                // the call, and `AT_FDCWD` with `X_OK | AT_EACCESS` only queries
                // effective execute permission.
                unsafe {
                    libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS)
                        == 0
                }
            }
            #[cfg(not(unix))]
            {
                true
            }
        })
}
