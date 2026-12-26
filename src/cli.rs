use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use std::path::PathBuf;

pub use crate::symbols::SymbolizerKind;

pub const DEFAULT_SAMPLE_FREQUENCY: u32 = 997;
pub const DEFAULT_PROFILE_DURATION_SECS: u32 = 3600;

#[derive(Debug, Parser)]
#[command(name = "hotlap", version)]
#[command(about = "Profile any application with the appropriate native OS tools")]
#[command(
    after_help = "Supported platforms: Linux and macOS.\n\nExamples:\n  hotlap cpu -- ./target/release/app   Launch and profile a command\n  hotlap cpu --pid 4242                Attach to a running process\n  hotlap analyze hotlap-runs/latest     Inspect a recorded run\n\nRuns are written to hotlap-runs/latest unless --out is given."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: CliCommand,
}

impl Cli {
    pub fn parse_from<I, T>(args: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        <Self as Parser>::parse_from(args)
    }
}

#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Allocations, peak heap, and leaks (alias: heap); launch or attach by PID on Linux.
    #[command(alias = "heap")]
    Memory(RunArgs),
    /// CPU hotspots and call paths; launch a command or attach by PID/TID.
    Cpu(RunArgs),
    /// Blocked/waiting threads and scheduler delays (perf sched/bpftrace, System Trace).
    Offcpu(RunArgs),
    /// Syscall counts and duration (alias: syscalls); strace or System Trace.
    #[command(alias = "syscalls")]
    Latency(RunArgs),
    /// OS worker threads, tokio-console task lanes, or both (--with-os-threads).
    Async(RunArgs),
    /// Unified entrypoint via --kind (cpu, memory/heap, offcpu, latency/syscalls, async).
    Profile(ProfileArgs),
    /// Report hotspots and category coverage from runs, folded stacks, or legacy SVGs.
    ///
    /// Modes: full report (default when omitted), top, search, syscalls, summary, diff.
    Analyze(FlamegraphReportArgs),
    /// Low-level offline folding, rendering, parsing, and summarization commands.
    Plumbing {
        #[command(subcommand)]
        command: PlumbingCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum PlumbingCommand {
    /// Fold perf.data or perf script output into collapsed stacks.
    Fold(FoldArgs),
    /// Dump raw perf script frames from perf.data.
    PerfScript(PerfScriptArgs),
    /// Render folded stacks into an SVG flamegraph.
    Flamegraph(FlamegraphArgs),
    /// Summarize a run directory or task-stitch log.
    Summarize(SummarizeArgs),
    /// Parse recorded artifacts into structured reports.
    Parse {
        #[command(subcommand)]
        command: ParseCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ParseCommand {
    /// Parse perf.data reports.
    Perf {
        #[command(subcommand)]
        command: ParsePerfCommand,
    },
    /// Parse folded stacks or SVG flamegraphs.
    Flamegraph {
        #[command(subcommand)]
        command: ParseFlamegraphCommand,
    },
    /// Parse `hotlap-tokio` HSTL v1/v2 binary or legacy JSONL task stitch logs.
    #[command(alias = "stitch")]
    Hstl {
        #[command(subcommand)]
        command: ParseHstlCommand,
    },
    /// Inspect and symbolize WebAssembly modules (`.wasm`).
    Wasm {
        #[command(subcommand)]
        command: ParseWasmCommand,
    },
    /// Parse Chrome `.cpuprofile`, Chrome Trace JSON, or Firefox Profiler JSON.
    #[command(
        alias = "browser",
        alias = "cpuprofile",
        alias = "chrome-trace",
        alias = "firefox-profile"
    )]
    BrowserProfile {
        #[command(subcommand)]
        command: ParseBrowserProfileCommand,
    },
    /// Parse Wasmtime `--profile=guest` JSON into folded stacks and summary.
    #[command(alias = "wasmtime-guest")]
    WasmGuest {
        #[command(subcommand)]
        command: ParseWasmGuestCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum ParsePerfCommand {
    /// Summarize samples, overhead, and top symbols from perf.data.
    Summary(ParsePerfSummaryArgs),
}

#[derive(Debug, Subcommand)]
pub enum ParseHstlCommand {
    /// Summarize poll latency percentiles, long polls, lifecycle counts, and worker balance.
    Summary(ParseHstlSummaryArgs),
}

#[derive(Debug, Subcommand)]
pub enum ParseWasmCommand {
    /// Summarize module metadata, hashes, `name` section, and embedded DWARF sections.
    Summary(ParseWasmSummaryArgs),
    /// Resolve a code-section-relative bytecode offset (hex or decimal) to source info.
    Resolve(ParseWasmResolveArgs),
}

#[derive(Debug, Subcommand)]
pub enum ParseBrowserProfileCommand {
    /// Summarize threads/workers, WASM phases, and unresolved WASM share; optionally write artifacts.
    Summary(ParseBrowserProfileSummaryArgs),
}

#[derive(Debug, Subcommand)]
pub enum ParseWasmGuestCommand {
    /// Summarize a Wasmtime guest profiler JSON file; optionally write folded stacks.
    Summary(ParseWasmGuestSummaryArgs),
}

#[derive(Debug, Subcommand)]
pub enum ParseFlamegraphCommand {
    /// Rank functions by inclusive or self coverage.
    Top(ParseFlamegraphTopArgs),
    /// Find functions by case-insensitive substring.
    Search(ParseFlamegraphSearchArgs),
    /// Show syscall frame coverage.
    Syscalls(ParseFlamegraphSyscallsArgs),
    /// Show exclusive categories.
    Summary(ParseFlamegraphSummaryArgs),
    /// Compare two recordings; deltas are percentage points, not speedups.
    Diff(ParseFlamegraphDiffArgs),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    /// CPU hotspots and call paths.
    Cpu,
    /// Allocations, peak live heap, temporary allocations, and leaks (alias: heap).
    #[value(alias = "heap")]
    Memory,
    /// Blocked/waiting threads and scheduler delays.
    Offcpu,
    /// Syscall counts and cumulative duration (alias: syscalls).
    #[value(alias = "syscalls")]
    Latency,
    /// Async runtime scheduling: OS worker threads or task-level lanes.
    Async,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum OffcpuChoice {
    PerfSched,
    Bpftrace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AsyncBackendChoice {
    Auto,
    OsThreads,
    Hstl,
    TokioConsole,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum PerfCallGraph {
    Fp,
    Dwarf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum PerfEvent {
    Default,
    CpuClock,
    TaskClock,
    Cycles,
}

impl std::fmt::Display for PerfEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default => formatter.write_str("default"),
            Self::CpuClock => formatter.write_str("cpu-clock"),
            Self::TaskClock => formatter.write_str("task-clock"),
            Self::Cycles => formatter.write_str("cycles"),
        }
    }
}

impl std::fmt::Display for PerfCallGraph {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fp => formatter.write_str("fp"),
            Self::Dwarf => formatter.write_str("dwarf,64000"),
        }
    }
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Override automatic blocked-time recorder selection.
    #[arg(long, value_enum)]
    pub offcpu_method: Option<OffcpuChoice>,
    /// Select async profiling backend.
    #[arg(long, value_enum)]
    pub async_backend: Option<AsyncBackendChoice>,
    /// Attach to an async profiling endpoint (`http://...` or `file://localhost/...`).
    #[arg(
        long = "async-endpoint",
        alias = "tokio-console-addr",
        conflicts_with_all = ["pid", "tids", "threads_of_pid"]
    )]
    pub tokio_console_addr: Option<String>,
    /// Capture OS worker-thread scheduling alongside async task profiling (multi-lane).
    #[arg(long)]
    pub with_os_threads: bool,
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
    #[arg(long, default_value_t = DEFAULT_SAMPLE_FREQUENCY)]
    pub frequency: u32,

    /// Linux perf event source.
    #[arg(long, value_enum, default_value_t = PerfEvent::Default)]
    pub event: PerfEvent,

    /// Linux perf call-graph unwinding mode.
    #[arg(long, value_enum, default_value_t = PerfCallGraph::Dwarf)]
    pub call_graph: PerfCallGraph,

    /// Attach to an existing process by PID (CPU profiling; Linux memory profiling).
    #[arg(long, conflicts_with_all = ["tids", "threads_of_pid"])]
    pub pid: Option<u32>,

    /// Attach to specific thread IDs, comma-separated or repeated (CPU profiling).
    #[arg(long = "tid", value_delimiter = ',', conflicts_with_all = ["pid", "threads_of_pid"])]
    pub tids: Vec<u32>,

    /// Attach to every thread of a process (CPU profiling).
    #[arg(long, conflicts_with_all = ["pid", "tids"])]
    pub threads_of_pid: Option<u32>,

    /// Attach duration in seconds (attach targets only).
    #[arg(long, default_value_t = DEFAULT_PROFILE_DURATION_SECS)]
    pub duration_secs: u32,

    /// Command to launch and profile; place it after `--`. Not needed with an attach target.
    #[arg(last = true, required_unless_present_any = ["pid", "tids", "threads_of_pid", "tokio_console_addr"])]
    pub command: Vec<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProfileInvocation {
    pub offcpu_method: Option<OffcpuChoice>,
    pub async_backend: Option<AsyncBackendChoice>,
    pub tokio_console_addr: Option<String>,
    pub with_os_threads: bool,
    pub kind: ProfileKind,
    pub out: Option<PathBuf>,
    pub name: Option<String>,
    pub json: bool,
    pub symbols: bool,
    pub symbolizer: SymbolizerKind,
    pub frequency: u32,
    pub event: PerfEvent,
    pub call_graph: PerfCallGraph,
    pub pid: Option<u32>,
    pub tids: Vec<u32>,
    pub threads_of_pid: Option<u32>,
    pub duration_secs: u32,
    pub command: Vec<String>,
}

impl CliCommand {
    #[must_use]
    pub fn profile_invocation(&self) -> Option<ProfileInvocation> {
        match self {
            Self::Memory(args) => Some(ProfileInvocation::from_run(ProfileKind::Memory, args)),
            Self::Cpu(args) => Some(ProfileInvocation::from_run(ProfileKind::Cpu, args)),
            Self::Offcpu(args) => Some(ProfileInvocation::from_run(ProfileKind::Offcpu, args)),
            Self::Latency(args) => Some(ProfileInvocation::from_run(ProfileKind::Latency, args)),
            Self::Async(args) => Some(ProfileInvocation::from_run(ProfileKind::Async, args)),
            Self::Profile(args) => Some(ProfileInvocation {
                offcpu_method: args.offcpu_method,
                async_backend: args.async_backend,
                tokio_console_addr: args.tokio_console_addr.clone(),
                with_os_threads: args.with_os_threads,
                kind: args.kind,
                out: args.out.clone(),
                name: args.name.clone(),
                json: args.json,
                symbols: profile_symbols_enabled(args.kind, args.no_symbols),
                symbolizer: args.symbolizer,
                frequency: args.frequency,
                event: args.event,
                call_graph: args.call_graph,
                pid: args.pid,
                tids: args.tids.clone(),
                threads_of_pid: args.threads_of_pid,
                duration_secs: args.duration_secs,
                command: args.command.clone(),
            }),
            Self::Plumbing { .. } | Self::Analyze(_) => None,
        }
    }

    #[must_use]
    pub fn requests_json(&self) -> bool {
        match self {
            Self::Memory(args)
            | Self::Cpu(args)
            | Self::Offcpu(args)
            | Self::Latency(args)
            | Self::Async(args) => args.json,
            Self::Profile(args) => args.json,
            Self::Analyze(args) => args.json,
            Self::Plumbing { command } => match command {
                PlumbingCommand::Summarize(args) => args.json,
                PlumbingCommand::Parse { command } => match command {
                    ParseCommand::Perf {
                        command: ParsePerfCommand::Summary(args),
                    } => args.json,
                    ParseCommand::Hstl {
                        command: ParseHstlCommand::Summary(args),
                    } => args.json,
                    ParseCommand::Wasm { command } => match command {
                        ParseWasmCommand::Summary(args) => args.json,
                        ParseWasmCommand::Resolve(args) => args.json,
                    },
                    ParseCommand::BrowserProfile {
                        command: ParseBrowserProfileCommand::Summary(args),
                    } => args.json,
                    ParseCommand::WasmGuest {
                        command: ParseWasmGuestCommand::Summary(args),
                    } => args.json,
                    ParseCommand::Flamegraph { command } => match command {
                        ParseFlamegraphCommand::Top(args) => args.json,
                        ParseFlamegraphCommand::Search(args) => args.json,
                        ParseFlamegraphCommand::Syscalls(args) => args.json,
                        ParseFlamegraphCommand::Summary(args) => args.json,
                        ParseFlamegraphCommand::Diff(args) => args.json,
                    },
                },
                PlumbingCommand::Fold(_)
                | PlumbingCommand::PerfScript(_)
                | PlumbingCommand::Flamegraph(_) => false,
            },
        }
    }
}

impl ProfileInvocation {
    fn from_run(kind: ProfileKind, args: &RunArgs) -> Self {
        Self {
            offcpu_method: args.offcpu_method,
            async_backend: args.async_backend,
            tokio_console_addr: args.tokio_console_addr.clone(),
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
            pid: args.pid,
            tids: args.tids.clone(),
            threads_of_pid: args.threads_of_pid,
            duration_secs: args.duration_secs,
            command: args.command.clone(),
        }
    }
}

pub(crate) fn profile_symbols_enabled(kind: ProfileKind, no_symbols: bool) -> bool {
    !no_symbols
        && matches!(
            kind,
            ProfileKind::Cpu | ProfileKind::Offcpu | ProfileKind::Async
        )
}

#[derive(Debug, Args)]
pub struct ProfileArgs {
    /// Override automatic blocked-time recorder selection.
    #[arg(long, value_enum)]
    pub offcpu_method: Option<OffcpuChoice>,
    /// Select async profiling backend.
    #[arg(long, value_enum)]
    pub async_backend: Option<AsyncBackendChoice>,
    /// Attach to an async profiling endpoint (`http://...` or `file://localhost/...`).
    #[arg(
        long = "async-endpoint",
        alias = "tokio-console-addr",
        conflicts_with_all = ["pid", "tids", "threads_of_pid"]
    )]
    pub tokio_console_addr: Option<String>,
    /// Capture OS worker-thread scheduling alongside async task profiling (multi-lane).
    #[arg(long)]
    pub with_os_threads: bool,
    /// Measurement to record: `cpu`, `memory`/`heap`, `offcpu`, `latency`/`syscalls`, or `async`.
    #[arg(long, value_enum, default_value_t = ProfileKind::Cpu)]
    pub kind: ProfileKind,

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
    #[arg(long, default_value_t = DEFAULT_SAMPLE_FREQUENCY)]
    pub frequency: u32,

    /// Linux perf event source.
    #[arg(long, value_enum, default_value_t = PerfEvent::Default)]
    pub event: PerfEvent,

    /// Linux perf call-graph unwinding mode.
    #[arg(long, value_enum, default_value_t = PerfCallGraph::Dwarf)]
    pub call_graph: PerfCallGraph,

    /// Attach to an existing process by PID (CPU profiling; Linux memory profiling).
    #[arg(long, conflicts_with_all = ["tids", "threads_of_pid"])]
    pub pid: Option<u32>,

    /// Attach to specific thread IDs, comma-separated or repeated (CPU profiling).
    #[arg(long = "tid", value_delimiter = ',', conflicts_with_all = ["pid", "threads_of_pid"])]
    pub tids: Vec<u32>,

    /// Attach to every thread of a process (CPU profiling).
    #[arg(long, conflicts_with_all = ["pid", "tids"])]
    pub threads_of_pid: Option<u32>,

    /// Attach duration in seconds (attach targets only).
    #[arg(long, default_value_t = DEFAULT_PROFILE_DURATION_SECS)]
    pub duration_secs: u32,

    /// Command to launch and profile; place it after `--`. Not needed with an attach target.
    #[arg(last = true, required_unless_present_any = ["pid", "tids", "threads_of_pid", "tokio_console_addr"])]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct InlineFrameArgs {
    /// Show DWARF inline frames, matching `perf script`'s default.
    #[arg(long, action = ArgAction::SetTrue, default_value_t = true, overrides_with = "no_inline")]
    pub inline: bool,

    /// Disable DWARF inline frames, matching `perf script --no-inline`.
    #[arg(long = "no-inline", action = ArgAction::SetTrue, overrides_with = "inline")]
    pub no_inline: bool,
}

impl InlineFrameArgs {
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.inline && !self.no_inline
    }
}

#[derive(Debug, Args)]
pub struct FoldArgs {
    /// Read an exported xctrace CPU XML file and include only this process.
    #[arg(
        long,
        conflicts_with_all = [
            "symbols",
            "symbolizer",
            "inline",
            "no_inline",
            "count_periods",
            "no_count_periods",
        ]
    )]
    pub xctrace_pid: Option<u32>,

    /// Weight folded samples by perf sample period (default).
    #[arg(long, action = ArgAction::SetTrue, default_value_t = true, overrides_with = "no_count_periods")]
    pub count_periods: bool,

    /// Count each sample as 1 instead of weighting by sample period.
    #[arg(long = "no-count-periods", action = ArgAction::SetTrue, overrides_with = "count_periods")]
    pub no_count_periods: bool,

    #[arg(long = "no-symbols", action = ArgAction::SetFalse, default_value_t = true)]
    pub symbols: bool,

    #[command(flatten)]
    pub inline_frames: InlineFrameArgs,

    #[arg(long, value_enum, default_value_t = SymbolizerKind::RustAddr2line)]
    pub symbolizer: SymbolizerKind,

    /// Optional Linux `perf-<pid>.map` file for unmapped JIT/WASM frames (repeatable).
    #[arg(long = "perf-map", value_name = "PATH")]
    pub perf_maps: Vec<PathBuf>,

    /// Optional Linux `jit-<pid>.dump` file for timestamp-aware JIT/WASM frames (repeatable).
    #[arg(long = "jitdump", value_name = "PATH")]
    pub jitdumps: Vec<PathBuf>,

    /// Directory containing `perf-<pid>.map` and/or `jit-<pid>.dump` files.
    #[arg(long = "jit-dir", value_name = "DIR")]
    pub jit_dir: Option<PathBuf>,

    pub input: PathBuf,
}

impl FoldArgs {
    #[must_use]
    pub fn count_periods_enabled(&self) -> bool {
        self.count_periods && !self.no_count_periods
    }
}

#[derive(Debug, Args)]
pub struct PerfScriptArgs {
    #[arg(long = "no-symbols", action = ArgAction::SetFalse, default_value_t = true)]
    pub symbols: bool,

    #[command(flatten)]
    pub inline_frames: InlineFrameArgs,

    #[arg(long, value_enum, default_value_t = SymbolizerKind::RustAddr2line)]
    pub symbolizer: SymbolizerKind,

    /// Optional Linux `perf-<pid>.map` file for unmapped JIT/WASM frames (repeatable).
    #[arg(long = "perf-map", value_name = "PATH")]
    pub perf_maps: Vec<PathBuf>,

    /// Optional Linux `jit-<pid>.dump` file for timestamp-aware JIT/WASM frames (repeatable).
    #[arg(long = "jitdump", value_name = "PATH")]
    pub jitdumps: Vec<PathBuf>,

    /// Directory containing `perf-<pid>.map` and/or `jit-<pid>.dump` files.
    #[arg(long = "jit-dir", value_name = "DIR")]
    pub jit_dir: Option<PathBuf>,

    pub input: PathBuf,
}

#[derive(Debug, Args)]
pub struct SummarizeArgs {
    #[arg(long)]
    pub json: bool,

    /// Artifact directory, `.hstl`/`.jsonl` task stitch log, `.wasm` module, or browser profile JSON.
    pub artifact_dir: PathBuf,
}

#[derive(Debug, Args)]
pub struct FlamegraphReportArgs {
    /// Select one measurement lane in a multi-lane recording or SVG (for example, `tasks_busy`).
    #[arg(long, global = true)]
    pub lane: Option<String>,

    /// Run directory, folded stacks file, or legacy SVG to analyze.
    pub input: PathBuf,

    /// Print the report as JSON.
    #[arg(long, global = true)]
    pub json: bool,

    /// Maximum rows per function table.
    #[arg(long, global = true, default_value_t = 10)]
    pub limit: usize,

    /// Minimum coverage (default: report/top/syscalls 1, search 0, diff 0.01).
    #[arg(long, global = true, value_parser = parse_coverage_percent)]
    pub min_percent: Option<f64>,

    /// Ordered JSON category rules for summaries and full reports.
    #[arg(long, global = true)]
    pub categories: Option<PathBuf>,

    #[command(subcommand)]
    pub mode: Option<FlamegraphReportCommand>,
}

#[derive(Debug, Subcommand)]
pub enum FlamegraphReportCommand {
    /// Rank functions by inclusive or self coverage.
    Top {
        #[arg(long = "self")]
        self_samples: bool,
    },
    /// Find functions by case-insensitive substring.
    Search {
        pattern: String,
        #[arg(long = "self")]
        self_samples: bool,
    },
    /// Show syscall frame coverage.
    Syscalls,
    /// Show exclusive categories.
    Summary,
    /// Compare matched workloads; deltas are percentage points, not speedups.
    Diff {
        other: PathBuf,
        #[arg(long = "self")]
        self_samples: bool,
    },
}

impl FlamegraphReportCommand {
    #[must_use]
    pub fn uses_self_samples(&self) -> bool {
        matches!(
            self,
            Self::Top { self_samples: true }
                | Self::Search {
                    self_samples: true,
                    ..
                }
                | Self::Diff {
                    self_samples: true,
                    ..
                }
        )
    }
}

fn parse_coverage_percent(value: &str) -> Result<f64, String> {
    let percent = value.parse::<f64>().map_err(|error| error.to_string())?;
    if percent.is_finite() && (0.0..=100.0).contains(&percent) {
        Ok(percent)
    } else {
        Err("percentage must be finite and between 0 and 100".to_owned())
    }
}

#[derive(Debug, Args)]
pub struct FlamegraphArgs {
    /// Read an exported xctrace CPU XML file and include only this process.
    #[arg(long, conflicts_with_all = ["symbols", "symbolizer", "inline", "no_inline"])]
    pub xctrace_pid: Option<u32>,

    pub input: PathBuf,

    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,

    #[arg(long = "no-symbols", action = ArgAction::SetFalse, default_value_t = true)]
    pub symbols: bool,

    #[command(flatten)]
    pub inline_frames: InlineFrameArgs,

    #[arg(long, value_enum, default_value_t = SymbolizerKind::RustAddr2line)]
    pub symbolizer: SymbolizerKind,

    #[arg(long, default_value = "CPU profile")]
    pub title: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlamegraphAnalysisMode {
    Top,
    Search,
    Syscalls,
    Summary,
    Diff,
}

#[derive(Debug)]
pub struct AnalyzeFlamegraphArgs {
    pub json: bool,
    pub mode: FlamegraphAnalysisMode,
    pub limit: usize,
    pub min_percent: f64,
    pub search: Option<String>,
    pub other: Option<PathBuf>,
    pub input: PathBuf,
}

#[derive(Debug)]
pub struct AnalyzePerfdataArgs {
    pub json: bool,
    pub limit: usize,
    pub input: PathBuf,
}

#[derive(Debug, Args)]
pub struct ParsePerfSummaryArgs {
    #[arg(long)]
    pub json: bool,

    #[arg(long, default_value_t = 30)]
    pub limit: usize,

    pub input: PathBuf,
}

#[derive(Debug, Args)]
pub struct ParseHstlSummaryArgs {
    #[arg(long)]
    pub json: bool,

    /// Maximum number of top tasks to include by busy duration.
    #[arg(long, default_value_t = 25)]
    pub limit: usize,

    /// Long-poll duration thresholds in nanoseconds (repeatable or comma-separated;
    /// defaults to 1ms, 5ms, and 10ms).
    #[arg(long = "threshold-ns", value_delimiter = ',')]
    pub thresholds_ns: Vec<u64>,

    pub input: PathBuf,
}

#[derive(Debug, Args)]
pub struct ParseWasmSummaryArgs {
    #[arg(long)]
    pub json: bool,

    pub input: PathBuf,
}

#[derive(Debug, Args)]
pub struct ParseWasmResolveArgs {
    #[arg(long)]
    pub json: bool,

    /// Optional unstripped `.wasm` debug sidecar verified by `build_id` or code-section hash.
    #[arg(long = "wasm-debug", value_name = "PATH")]
    pub wasm_debug: Option<PathBuf>,

    /// Optional Source Map v3 (`.wasm.map`) fallback when DWARF is absent.
    #[arg(long = "source-map", value_name = "PATH")]
    pub source_map: Option<PathBuf>,

    /// Path to the `.wasm` module.
    pub input: PathBuf,

    /// Code-section-relative bytecode offset (decimal or `0x` hex).
    pub offset: String,
}

#[derive(Debug, Args)]
pub struct ParseBrowserProfileSummaryArgs {
    #[arg(long)]
    pub json: bool,

    /// Local `.wasm` modules used to symbolize `wasm://wasm/<hash>` frames (repeatable).
    #[arg(long = "wasm-debug", value_name = "PATH")]
    pub wasm_debug: Vec<PathBuf>,

    /// Optional directory where `summary.json`, `summary.txt`, and folded stacks are written.
    #[arg(short = 'o', long, value_name = "DIR")]
    pub out: Option<PathBuf>,

    pub input: PathBuf,
}

#[derive(Debug, Args)]
pub struct ParseWasmGuestSummaryArgs {
    #[arg(long)]
    pub json: bool,

    /// Optional directory where `stacks.wasm.guest.folded` and `summary.json` are written.
    #[arg(short = 'o', long, value_name = "DIR")]
    pub out: Option<PathBuf>,

    pub input: PathBuf,
}

impl ParsePerfSummaryArgs {
    #[must_use]
    pub fn analyze_args(&self) -> AnalyzePerfdataArgs {
        AnalyzePerfdataArgs {
            json: self.json,
            limit: self.limit,
            input: self.input.clone(),
        }
    }
}

#[derive(Debug, Args)]
pub struct ParseFlamegraphTopArgs {
    #[arg(long)]
    pub json: bool,

    #[arg(long, default_value_t = 30)]
    pub limit: usize,

    #[arg(long, default_value_t = 1.0, value_parser = parse_coverage_percent)]
    pub min_percent: f64,

    pub input: PathBuf,
}

impl ParseFlamegraphTopArgs {
    #[must_use]
    pub fn analyze_args(&self) -> AnalyzeFlamegraphArgs {
        AnalyzeFlamegraphArgs {
            json: self.json,
            mode: FlamegraphAnalysisMode::Top,
            limit: self.limit,
            min_percent: self.min_percent,
            search: None,
            other: None,
            input: self.input.clone(),
        }
    }
}

#[derive(Debug, Args)]
pub struct ParseFlamegraphSearchArgs {
    #[arg(long)]
    pub json: bool,

    pub input: PathBuf,
    pub pattern: String,
}

impl ParseFlamegraphSearchArgs {
    #[must_use]
    pub fn analyze_args(&self) -> AnalyzeFlamegraphArgs {
        AnalyzeFlamegraphArgs {
            json: self.json,
            mode: FlamegraphAnalysisMode::Search,
            limit: usize::MAX,
            min_percent: 0.0,
            search: Some(self.pattern.clone()),
            other: None,
            input: self.input.clone(),
        }
    }
}

#[derive(Debug, Args)]
pub struct ParseFlamegraphSyscallsArgs {
    #[arg(long)]
    pub json: bool,

    pub input: PathBuf,
}

impl ParseFlamegraphSyscallsArgs {
    #[must_use]
    pub fn analyze_args(&self) -> AnalyzeFlamegraphArgs {
        AnalyzeFlamegraphArgs {
            json: self.json,
            mode: FlamegraphAnalysisMode::Syscalls,
            limit: usize::MAX,
            min_percent: 0.0,
            search: None,
            other: None,
            input: self.input.clone(),
        }
    }
}

#[derive(Debug, Args)]
pub struct ParseFlamegraphSummaryArgs {
    #[arg(long)]
    pub json: bool,

    pub input: PathBuf,
}

impl ParseFlamegraphSummaryArgs {
    #[must_use]
    pub fn analyze_args(&self) -> AnalyzeFlamegraphArgs {
        AnalyzeFlamegraphArgs {
            json: self.json,
            mode: FlamegraphAnalysisMode::Summary,
            limit: 30,
            min_percent: 1.0,
            search: None,
            other: None,
            input: self.input.clone(),
        }
    }
}

#[derive(Debug, Args)]
pub struct ParseFlamegraphDiffArgs {
    #[arg(long)]
    pub json: bool,

    #[arg(long, default_value_t = 1.0, value_parser = parse_coverage_percent)]
    pub min_percent: f64,

    pub before: PathBuf,
    pub after: PathBuf,
}

impl ParseFlamegraphDiffArgs {
    #[must_use]
    pub fn analyze_args(&self) -> AnalyzeFlamegraphArgs {
        AnalyzeFlamegraphArgs {
            json: self.json,
            mode: FlamegraphAnalysisMode::Diff,
            limit: usize::MAX,
            min_percent: self.min_percent,
            search: None,
            other: Some(self.after.clone()),
            input: self.before.clone(),
        }
    }
}
