use std::fmt::Write as _;
use std::io::{ErrorKind, Write};
use std::path::Path;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CliOutput {
    pub stdout: String,
    pub stderr: String,
    /// Process status, independent of whether output and artifact writes succeed.
    pub exit_code: u8,
}

pub(crate) struct PipeWriter<W> {
    writer: W,
    broken_pipe: bool,
}

impl<W> PipeWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            broken_pipe: false,
        }
    }

    pub fn broken_pipe(&self) -> bool {
        self.broken_pipe
    }
}

impl<W: Write> Write for PipeWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let result = self.writer.write(bytes);
        if let Err(error) = &result {
            self.broken_pipe |= error.kind() == ErrorKind::BrokenPipe;
        }
        result
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let result = self.writer.flush();
        if let Err(error) = &result {
            self.broken_pipe |= error.kind() == ErrorKind::BrokenPipe;
        }
        result
    }
}

/// Writes CLI output to the provided streams.
///
/// # Errors
///
/// Returns an I/O error when writing to either stream fails for a reason other
/// than a broken pipe.
pub fn write_cli_output(
    output: &CliOutput,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> std::io::Result<()> {
    write_all_or_ignore_broken_pipe(&mut stdout, output.stdout.as_bytes())?;
    write_all_or_ignore_broken_pipe(&mut stderr, output.stderr.as_bytes())?;
    Ok(())
}

fn write_all_or_ignore_broken_pipe(writer: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    match writer.write_all(bytes) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error),
    }
}

/// Stable machine-readable classifier carried by JSON failure envelopes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorReason {
    MissingInput,
    InvalidArgument,
    InvalidData,
    IncompatibleComparison,
    PermissionDenied,
    MissingTool,
    UnsupportedOption,
    Interrupted,
    WorkloadFailed,
    IoError,
    InternalError,
}

impl ErrorReason {
    /// Returns the stable `snake_case` name used in machine output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingInput => "missing_input",
            Self::InvalidArgument => "invalid_argument",
            Self::InvalidData => "invalid_data",
            Self::IncompatibleComparison => "incompatible_comparison",
            Self::PermissionDenied => "permission_denied",
            Self::MissingTool => "missing_tool",
            Self::UnsupportedOption => "unsupported_option",
            Self::Interrupted => "interrupted",
            Self::WorkloadFailed => "workload_failed",
            Self::IoError => "io_error",
            Self::InternalError => "internal_error",
        }
    }

    /// Classifies an error by I/O kind first, then by the full message chain.
    ///
    /// Lossy heuristics are confined to this classifier; the original error is
    /// never rewritten, so its text stays available to callers and tests.
    #[must_use]
    pub fn from_error(error: &(dyn std::error::Error + 'static)) -> Self {
        let mut message = String::new();
        let mut io_kind = None;
        let mut current = Some(error);
        while let Some(error) = current {
            if io_kind.is_none() {
                io_kind = error
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind);
            }
            if !message.is_empty() {
                message.push_str(": ");
            }
            message.push_str(&error.to_string());
            current = error.source();
        }
        if let Some(kind) = io_kind {
            match kind {
                ErrorKind::NotFound => return Self::MissingInput,
                ErrorKind::PermissionDenied => return Self::PermissionDenied,
                ErrorKind::Interrupted => return Self::Interrupted,
                ErrorKind::InvalidData => {
                    return if message.to_ascii_lowercase().contains("incompatible") {
                        Self::IncompatibleComparison
                    } else {
                        Self::InvalidData
                    };
                }
                _ => {}
            }
        }
        Self::from_message(&message)
    }

    /// Classifies an error from its rendered message alone.
    #[must_use]
    pub fn from_message(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|needle| lower.contains(*needle));
        if lower.contains("incompatible") {
            return Self::IncompatibleComparison;
        }
        if has(&["no such process"]) {
            return Self::InvalidArgument;
        }
        if has(&[
            "permission denied",
            "not permitted",
            "operation not permitted",
            "requires root",
            "cap_perfmon",
            "sudo",
            "ptrace_scope",
            "could not attach to process",
        ]) {
            return Self::PermissionDenied;
        }
        if has(&[
            "not found on path",
            "missing recorder",
            "is required on macos",
            "install the matching",
            "no usable",
            "tool not found",
            "requires a usable",
            "requires hotlap-addr2line",
            "is required but was not found",
        ]) {
            return Self::MissingTool;
        }
        if has(&[
            "not supported",
            "unsupported",
            "does not support",
            "is only available for",
            "is only supported with",
            "has no folded stacks",
            "cannot attach to individual threads",
        ]) {
            return Self::UnsupportedOption;
        }
        if has(&[
            "cannot be combined",
            "cannot be used with",
            "cannot pair",
            "is not allowed with",
            "unexpected argument",
            "invalid value",
            "invalid argument",
            "must be positive",
            "requires a positive",
            "requires a workload",
            "requires a command",
            "requires an async task collector",
            "accepts only one of --pid",
        ]) {
            return Self::InvalidArgument;
        }
        if has(&["interrupted", "cancelled", "canceled"]) {
            return Self::Interrupted;
        }
        if has(&[
            "no such file",
            "not found",
            "does not contain",
            "does not exist",
        ]) {
            return Self::MissingInput;
        }
        if has(&[
            "workload",
            "child exited",
            "exited with",
            "capture failed",
            "recorder",
        ]) {
            return Self::WorkloadFailed;
        }
        if has(&["invalid", "malformed", "corrupt", "parse", "expected"]) {
            return Self::InvalidData;
        }
        Self::InternalError
    }

    /// Returns the stage that usually produces this reason.
    #[must_use]
    pub const fn default_stage(self) -> ErrorStage {
        match self {
            Self::MissingTool
            | Self::PermissionDenied
            | Self::UnsupportedOption
            | Self::InvalidArgument
            | Self::MissingInput
            | Self::IoError => ErrorStage::Preflight,
            Self::InvalidData | Self::IncompatibleComparison => ErrorStage::Analyze,
            Self::Interrupted | Self::WorkloadFailed | Self::InternalError => ErrorStage::Capture,
        }
    }

    /// Returns an actionable remedy for non-JSON stderr, if one is known.
    #[must_use]
    pub const fn remedy(self) -> &'static str {
        match self {
            Self::MissingInput => {
                "check that the input path exists, or pass an artifact directory written by `hotlap`"
            }
            Self::InvalidArgument => {
                "run `hotlap <command> --help` to see valid arguments and values"
            }
            Self::InvalidData => {
                "check that the input is a valid perf.data, folded-stack, flamegraph SVG, or artifact directory"
            }
            Self::IncompatibleComparison => {
                "diff only captures with the same unit, measurement quantity, and scope; compare matching lanes"
            }
            Self::PermissionDenied => {
                "re-run with the privileges the recorder needs (for example sudo for perf) or fix file permissions"
            }
            Self::MissingTool => {
                "install the required profiler/tool, or select a backend that is available on this host"
            }
            Self::UnsupportedOption => {
                "remove the conflicting option or choose a supported combination (`hotlap <command> --help`)"
            }
            Self::Interrupted => {
                "the capture was interrupted; re-run if you need a complete recording"
            }
            Self::WorkloadFailed => {
                "inspect the workload output under the artifact directory's stdout.log and stderr.log"
            }
            Self::IoError => {
                "check filesystem permissions, free space, and that the path is readable"
            }
            Self::InternalError => {
                "re-run the same command and report its stderr if it keeps failing"
            }
        }
    }
}

/// Pipeline stage that produced a CLI failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorStage {
    CliParse,
    Preflight,
    Capture,
    Analyze,
    Plumbing,
    Cargo,
}

impl ErrorStage {
    /// Returns the stable `snake_case` name used in machine output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CliParse => "cli_parse",
            Self::Preflight => "preflight",
            Self::Capture => "capture",
            Self::Analyze => "analyze",
            Self::Plumbing => "plumbing",
            Self::Cargo => "cargo",
        }
    }
}

/// Formats a CLI failure for non-JSON stderr, naming the stage and a remedy.
#[must_use]
pub fn format_cli_error(error: &(dyn std::error::Error + 'static)) -> String {
    let reason = ErrorReason::from_error(error);
    let stage = find_error_stage(error).unwrap_or_else(|| reason.default_stage());
    let mut text = format!(
        "error: {}: {}\n",
        stage.as_str(),
        crate::folded::printable_field(&crate::beam::detect::redact_diagnostic(&error.to_string()))
    );
    let _ = writeln!(text, "hint: {}", reason.remedy());
    text
}

/// Error wrapper that preserves the failing CLI stage without guessing from text.
#[derive(Debug)]
pub struct StageError {
    pub stage: ErrorStage,
    pub message: String,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl StageError {
    #[must_use]
    pub fn new(stage: ErrorStage, message: impl Into<String>) -> Self {
        Self {
            stage,
            message: message.into(),
            source: None,
        }
    }

    #[must_use]
    pub fn with_source(
        stage: ErrorStage,
        source: Box<dyn std::error::Error + Send + Sync>,
    ) -> Self {
        let message = source.to_string();
        Self {
            stage,
            message,
            source: Some(source),
        }
    }

    #[must_use]
    pub fn wrap(
        stage: ErrorStage,
        error: &(dyn std::error::Error + 'static),
    ) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(Self {
            stage,
            message: error.to_string(),
            source: None,
        })
    }
}

impl std::fmt::Display for StageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for StageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|err| err as &(dyn std::error::Error + 'static))
    }
}

/// Returns the explicit stage attached to `error` (walking `.source()`), if any.
#[must_use]
pub fn find_error_stage(error: &(dyn std::error::Error + 'static)) -> Option<ErrorStage> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(staged) = err.downcast_ref::<StageError>() {
            return Some(staged.stage);
        }
        current = err.source();
    }
    None
}
/// Adds the failing operation and path to an I/O error while keeping its kind.
#[must_use]
pub fn with_path_context(context: &str, path: &Path, error: &std::io::Error) -> std::io::Error {
    std::io::Error::new(
        error.kind(),
        format!("{context} '{}': {error}", path.display()),
    )
}

/// Quotes a path for a POSIX shell only when it needs quoting.
#[must_use]
pub fn quote_path(path: &Path) -> String {
    quote_shell_word(&path.to_string_lossy())
}

fn quote_shell_word(word: &str) -> String {
    let safe = !word.is_empty()
        && word.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b',' | b'='
                )
        });
    if safe {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Data for the post-capture completion report written to stderr.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompletionSummary {
    pub kind: String,
    pub backend: String,
    pub artifact_dir: std::path::PathBuf,
    pub exit_code: u8,
    pub workload_outcome: Option<crate::backends::WorkloadOutcome>,
    pub duration_limited: bool,
    pub duration_secs: Option<u32>,
    pub loss_reported: bool,
    pub flamegraph_available: bool,
    pub lane: Option<String>,
}

impl CompletionSummary {
    /// Renders the multi-line report with one runnable follow-up command.
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(
            text,
            "hotlap: {} capture complete ({})",
            self.kind, self.backend
        );
        let _ = writeln!(text, "artifacts: {}", quote_path(&self.artifact_dir));
        let _ = writeln!(text, "quality: {}", self.quality());
        let _ = writeln!(text, "Next: {}", self.next_command());
        text
    }

    fn quality(&self) -> String {
        let mut quality = match self.workload_outcome {
            Some(crate::backends::WorkloadOutcome::Completed(code)) => {
                format!("workload exit {code}")
            }
            Some(crate::backends::WorkloadOutcome::DurationLimited) => self.duration_limited_text(),
            Some(crate::backends::WorkloadOutcome::Interrupted) => {
                "interrupted; capture may be partial".to_owned()
            }
            Some(crate::backends::WorkloadOutcome::Incomplete) => {
                "incomplete capture; results may be partial".to_owned()
            }
            Some(crate::backends::WorkloadOutcome::Unobserved) => {
                "recorder finished (workload unobserved)".to_owned()
            }
            None if self.duration_limited => self.duration_limited_text(),
            None => format!("workload exit {}", self.exit_code),
        };
        if self.loss_reported {
            quality.push_str("; loss counters reported (see summary.json; counters may overlap)");
        }
        quality
    }

    fn duration_limited_text(&self) -> String {
        match self.duration_secs {
            Some(secs) => format!("duration limited after {secs}s; capture may be partial"),
            None => "duration limited; capture may be partial".to_owned(),
        }
    }

    fn next_command(&self) -> String {
        let dir = quote_cli_path(&self.artifact_dir);
        if let Some(lane) = &self.lane {
            format!("hotlap analyze {dir} --lane {} top", quote_shell_word(lane))
        } else if self.flamegraph_available {
            format!("hotlap analyze {dir} top --self")
        } else {
            format!("hotlap plumbing summarize {dir}")
        }
    }
}

fn quote_cli_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if path.is_relative() && text.starts_with('-') {
        quote_shell_word(&format!("./{text}"))
    } else {
        quote_shell_word(&text)
    }
}
