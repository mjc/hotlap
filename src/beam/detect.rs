use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const REDACTED_VALUE: &str = "[REDACTED]";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeamLaunchHint {
    Erl,
    Elixir,
    Iex,
    Escript,
    MixTest,
    MixPhxServer,
    MixOther,
    ReleaseScript,
}

impl BeamLaunchHint {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Erl => "erl",
            Self::Elixir => "elixir",
            Self::Iex => "iex",
            Self::Escript => "escript",
            Self::MixTest => "mix_test",
            Self::MixPhxServer => "mix_phx_server",
            Self::MixOther => "mix_other",
            Self::ReleaseScript => "release_script",
        }
    }
}

/// Snapshot of a running OS process observed during capture or preflight.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessSnapshot {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ppid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ns: Option<u64>,
    pub executable: String,
    #[serde(default)]
    pub argv: Vec<String>,
}

/// A live attach identity is scoped to a single PID. Never read unrelated argv.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AttachIdentity {
    pid: u32,
    start: String,
    image: String,
    file_identity: Option<(u64, u64)>,
    bound_to_process: bool,
}

impl AttachIdentity {
    #[cfg(target_os = "linux")]
    pub(crate) fn observe(pid: u32) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;

        let process = crate::platform::read_process_identity(pid)?;
        let exe_link = format!("/proc/{pid}/exe");
        let exe_path = std::fs::read_link(&exe_link).ok()?;
        let image = exe_path.to_str()?.to_owned();
        if !is_beam_proc_exe_link(&image) {
            return None;
        }
        let (file, meta) = open_regular_nonblock(Path::new(&exe_link))?;
        if !is_verified_beam_reader(file) || !process.matches_live() {
            return None;
        }
        Some(Self {
            pid,
            start: format!("boot ticks {}", process.start_ticks),
            image,
            file_identity: Some((meta.dev(), meta.ino())),
            bound_to_process: true,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn observe(pid: u32) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;

        let output = std::process::Command::new("/bin/ps")
            .env("LC_ALL", "C")
            .args(["-ww", "-p", &pid.to_string(), "-o", "lstart=,comm="])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let row = std::str::from_utf8(&output.stdout).ok()?.trim();
        let (start, image) = row.split_at_checked(24)?;
        let image = image.trim();
        if !is_beam_image(image) {
            return None;
        }
        let (file, meta) = open_regular_nonblock(Path::new(image))?;
        if !is_verified_beam_reader(file) {
            return None;
        }
        Some(Self {
            pid,
            start: start.to_owned(),
            image: image.to_owned(),
            file_identity: Some((meta.dev(), meta.ino())),
            bound_to_process: false,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn observe(_: u32) -> Option<Self> {
        None
    }

    pub(crate) fn evidence(&self, after: Option<&Self>) -> String {
        if after == Some(self) {
            if self.bound_to_process {
                format!(
                    "BEAM image observed at both attach boundaries for PID {} (start {}). Native samples cover OS threads.",
                    self.pid, self.start
                )
            } else {
                format!(
                    "BEAM image name and launch timestamp observed at both attach boundaries for PID {} (start {}); executable object could not be bound directly to the running process. Native samples cover OS threads.",
                    self.pid, self.start
                )
            }
        } else {
            format!(
                "BEAM PID {} exited, changed identity or became inaccessible during attach. VM attribution unavailable.",
                self.pid
            )
        }
    }
}

/// Verified BEAM VM identity retained across `exec` and launcher trees.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamVmIdentity {
    pub lifetime_id: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ppid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ns: Option<u64>,
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<BeamLaunchHint>,
    #[serde(default)]
    pub launcher_chain: Vec<u32>,
    #[serde(default)]
    pub redacted_argv: Vec<String>,
    #[serde(default)]
    pub verified: bool,
}

/// Detection outcome preserving requested vs actual backend, provenance, and redaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamDetectionReport {
    pub vms: Vec<BeamVmIdentity>,
    pub launcher_pids: Vec<u32>,
    pub sibling_pids: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<BeamLaunchHint>,
    pub confirmed: bool,
    pub requested_backend: String,
    pub actual_backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub control_provenance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(default)]
    pub redacted_diagnostics: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BeamDetectError {
    PidReuseConflict {
        pid: u32,
        first_start_ns: Option<u64>,
        second_start_ns: Option<u64>,
    },
}

impl fmt::Display for BeamDetectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PidReuseConflict {
                pid,
                first_start_ns,
                second_start_ns,
            } => write!(
                f,
                "PID reuse detected for pid {pid}: start_ns {first_start_ns:?} vs {second_start_ns:?}"
            ),
        }
    }
}

impl std::error::Error for BeamDetectError {}

fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
}

/// Classifies command arguments as a **hint only** — never proof that a BEAM VM ran.
#[must_use]
pub fn classify_launch_hint(argv: &[String]) -> Option<BeamLaunchHint> {
    let first = argv.first()?;
    let bin = basename(first);
    match bin {
        "erl" | "erlexec" => Some(BeamLaunchHint::Erl),
        "elixir" => Some(BeamLaunchHint::Elixir),
        "iex" => Some(BeamLaunchHint::Iex),
        "escript" => Some(BeamLaunchHint::Escript),
        "mix" => match argv.get(1).map(String::as_str) {
            Some("test") => Some(BeamLaunchHint::MixTest),
            Some("phx.server") => Some(BeamLaunchHint::MixPhxServer),
            _ => Some(BeamLaunchHint::MixOther),
        },
        _ => {
            let sub = argv.get(1).map(String::as_str);
            if first.contains("/rel/")
                && first.contains("/bin/")
                && matches!(
                    sub,
                    Some("start" | "start_iex" | "foreground" | "daemon" | "eval" | "rpc")
                )
            {
                Some(BeamLaunchHint::ReleaseScript)
            } else {
                None
            }
        }
    }
}

/// Returns `true` when `executable`'s basename matches a known BEAM emulator image name.
/// This is a name match only and does not prove the binary is actually an OTP emulator.
#[must_use]
pub fn is_beam_image(executable: &str) -> bool {
    let name = basename(executable);
    matches!(
        name,
        "beam" | "beam.smp" | "beam.debug.smp" | "beam.asan.smp"
    )
}

fn open_regular_nonblock(path: &Path) -> Option<(std::fs::File, std::fs::Metadata)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    meta.is_file().then_some((file, meta))
}

/// Verifies that `path` has a BEAM emulator image name, is a regular ELF or Mach-O binary,
/// and contains core ERTS markers (`erts_internal` and `erl_init`) within a bounded scan.
#[must_use]
pub fn is_verified_beam_executable(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !is_beam_image(name) {
        return false;
    }
    let Some((file, _)) = open_regular_nonblock(path) else {
        return false;
    };
    is_verified_beam_reader(file)
}

fn is_verified_beam_reader(file: std::fs::File) -> bool {
    use std::io::Read as _;

    const MAX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
    const CHUNK_BYTES: usize = 64 * 1024;
    const OVERLAP_BYTES: usize = 32;
    const MARKER_ERTS: &[u8] = b"erts_internal";
    const MARKER_INIT: &[u8] = b"erl_init";

    let mut reader = file.take(MAX_SCAN_BYTES);
    let mut buf = vec![0_u8; OVERLAP_BYTES + CHUNK_BYTES];
    let mut carry = 0_usize;
    let mut saw_magic = false;
    let mut saw_erts = false;
    let mut saw_init = false;
    loop {
        let Ok(read) = reader.read(&mut buf[carry..]) else {
            return false;
        };
        if read == 0 {
            break;
        }
        let window = &buf[..carry + read];
        if !saw_magic {
            if !has_native_executable_magic(window) {
                return false;
            }
            saw_magic = true;
        }
        if !saw_erts {
            saw_erts = window
                .windows(MARKER_ERTS.len())
                .any(|slice| slice == MARKER_ERTS);
        }
        if !saw_init {
            saw_init = window
                .windows(MARKER_INIT.len())
                .any(|slice| slice == MARKER_INIT);
        }
        if saw_erts && saw_init {
            return true;
        }
        let win_len = window.len();
        carry = win_len.min(OVERLAP_BYTES);
        buf.copy_within(win_len - carry..win_len, 0);
    }
    false
}

fn has_native_executable_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && matches!(
            &bytes[..4],
            b"\x7fELF"
                | [0xfe, 0xed, 0xfa, 0xce | 0xcf]
                | [0xce | 0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
                | [0xbe, 0xba, 0xfe, 0xca]
        )
}

/// Detects candidate BEAM VMs from process snapshots without modifying workloads or probing
/// remote/distribution endpoints. Rejects PID reuse conflicts and ambiguous missing-start
/// duplicates across snapshots.
///
/// Basename matches alone are treated as unverified image hints (`confirmed = false`).
/// Confirmation requires a verified emulator executable on disk; launch ownership further
/// requires callers to scope `snapshots` to the launched root process tree.
///
/// # Errors
/// Returns [`BeamDetectError::PidReuseConflict`] if two snapshots share a PID with different
/// start timestamps, or share a PID with missing `start_ns` and different executables.
pub fn detect_beam_vms(
    launch_argv: &[String],
    snapshots: &[ProcessSnapshot],
    requested_backend: &str,
    actual_backend: &str,
    fallback_reason: Option<String>,
    diagnostics: &[String],
) -> Result<BeamDetectionReport, BeamDetectError> {
    let hint = classify_launch_hint(launch_argv);
    let mut by_pid = BTreeMap::<u32, &ProcessSnapshot>::new();
    for snap in snapshots {
        if let Some(prev) = by_pid.get(&snap.pid) {
            if prev.start_ns != snap.start_ns
                || (prev.start_ns.is_none() && prev.executable != snap.executable)
            {
                return Err(BeamDetectError::PidReuseConflict {
                    pid: snap.pid,
                    first_start_ns: prev.start_ns,
                    second_start_ns: snap.start_ns,
                });
            }
            // Preserve emulator image evidence across out-of-order exec snapshots of one lifetime.
            if is_beam_image(&prev.executable) && !is_beam_image(&snap.executable) {
                continue;
            }
        }
        by_pid.insert(snap.pid, snap);
    }

    let mut vms = Vec::new();
    let mut vm_pids = BTreeSet::new();
    let mut launcher_set = BTreeSet::new();
    let mut verified_count = 0_usize;

    for snap in by_pid.values() {
        if !is_beam_image(&snap.executable) {
            continue;
        }
        let verified = is_verified_beam_executable(Path::new(&snap.executable));
        if verified {
            verified_count += 1;
        }
        vm_pids.insert(snap.pid);
        let mut chain = Vec::new();
        let mut cursor = snap.ppid;
        let mut visited = BTreeSet::new();
        visited.insert(snap.pid);
        while let Some(ppid) = cursor {
            if !visited.insert(ppid) {
                break;
            }
            if let Some(parent) = by_pid.get(&ppid) {
                chain.push(parent.pid);
                if verified {
                    launcher_set.insert(parent.pid);
                }
                cursor = parent.ppid;
            } else {
                break;
            }
        }
        chain.reverse();
        let lifetime_id = match snap.start_ns {
            Some(start) => format!("beam-pid-{}-start-{start}", snap.pid),
            None => format!("beam-pid-{}-start-unknown", snap.pid),
        };
        vms.push(BeamVmIdentity {
            lifetime_id,
            pid: snap.pid,
            ppid: snap.ppid,
            start_ns: snap.start_ns,
            image: snap.executable.clone(),
            hint,
            launcher_chain: chain,
            redacted_argv: redact_argv(&snap.argv),
            verified,
        });
    }

    if verified_count == 0 {
        for vm in &vms {
            for &pid in &vm.launcher_chain {
                launcher_set.insert(pid);
            }
        }
    }
    let launcher_pids: Vec<u32> = launcher_set
        .into_iter()
        .filter(|pid| !vm_pids.contains(pid))
        .collect();
    let sibling_pids: Vec<u32> = by_pid
        .keys()
        .copied()
        .filter(|pid| !vm_pids.contains(pid) && !launcher_pids.contains(pid))
        .collect();
    let confirmed = verified_count > 0;
    let has_unverified = verified_count < vms.len();
    let (control_provenance, remediation) =
        detection_provenance(confirmed, has_unverified, !vms.is_empty(), hint);

    Ok(BeamDetectionReport {
        vms,
        launcher_pids,
        sibling_pids,
        hint,
        confirmed,
        requested_backend: requested_backend.to_owned(),
        actual_backend: actual_backend.to_owned(),
        fallback_reason: fallback_reason.map(|r| redact_diagnostic(&r)),
        control_provenance,
        remediation,
        redacted_diagnostics: diagnostics.iter().map(|d| redact_diagnostic(d)).collect(),
    })
}

fn detection_provenance(
    confirmed: bool,
    has_unverified: bool,
    has_image_match: bool,
    hint: Option<BeamLaunchHint>,
) -> (String, Option<String>) {
    if confirmed && has_unverified {
        (
            "mixed_verified_and_hint".to_owned(),
            Some(
                "one or more candidate images matched a BEAM name without executable verification"
                    .to_owned(),
            ),
        )
    } else if confirmed {
        ("verified_beam_image".to_owned(), None)
    } else if has_image_match {
        (
            "image_name_hint_only".to_owned(),
            Some(
                "process executable matched a BEAM image name, but emulator identity was not verified on disk"
                    .to_owned(),
            ),
        )
    } else if hint.is_some() {
        (
            "launch_hint_only".to_owned(),
            Some(
                "launch command looked like BEAM, but no verified beam/beam.smp image was observed"
                    .to_owned(),
            ),
        )
    } else {
        ("no_beam_signal".to_owned(), None)
    }
}

fn is_cookie_flag(flag: &str) -> bool {
    matches!(flag, "-setcookie" | "--cookie" | "-cookie")
}

/// Produces a safe persistence copy. The recorder still receives the original argv.
#[must_use]
pub fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut safe = Vec::with_capacity(argv.len());
    let mut remaining = argv.iter().peekable();
    while let Some(arg) = remaining.next() {
        if arg == "-env"
            && let Some(key) =
                remaining.next_if(|s| matches!(s.as_str(), "RELEASE_COOKIE" | "ERL_COOKIE"))
        {
            safe.extend([arg.clone(), key.clone()]);
        } else if is_cookie_flag(arg) {
            safe.push(arg.clone());
        } else {
            safe.push(redact_diagnostic(arg));
            continue;
        }
        if remaining.next().is_some() {
            safe.push(REDACTED_VALUE.to_owned());
        }
        // OTP accepts both -setcookie COOKIE and -setcookie NODE COOKIE.
        if arg == "-setcookie" && remaining.next_if(|s| !s.starts_with('-')).is_some() {
            safe.push(REDACTED_VALUE.to_owned());
        }
    }
    safe
}

/// Joins argv only after applying the persistence redactor.
#[must_use]
pub fn safe_command_line(argv: &[String]) -> String {
    redact_argv(argv).join(" ")
}

/// Returns `true` when argv carries a supported cookie-bearing CLI flag, `-env`
/// binding, env assignment, or embedded cookie option that would expose a secret
/// if persisted into a launch script or raw trace.
#[must_use]
pub(crate) fn command_contains_cookie_argument(argv: &[String]) -> bool {
    let mut remaining = argv.iter().peekable();
    while let Some(arg) = remaining.next() {
        if arg == "-env"
            && remaining
                .next_if(|s| matches!(s.as_str(), "RELEASE_COOKIE" | "ERL_COOKIE"))
                .is_some()
        {
            return true;
        }
        if is_cookie_flag(arg) {
            return true;
        }
        if let Some((key, _)) = arg.split_once('=')
            && (is_cookie_flag(key) || matches!(key, "RELEASE_COOKIE" | "ERL_COOKIE"))
        {
            return true;
        }
        if cookie_prefix(arg).is_some() {
            return true;
        }
    }
    false
}

fn preceded_by_env_flag(before: &str) -> bool {
    let trimmed =
        before.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ','));
    let Some(prefix) = trimmed.strip_suffix("-env") else {
        return false;
    };
    prefix
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
}

// Once a command has been flattened into text, nested quotes and token
// boundaries cannot be recovered reliably. Omit the remainder of that field.
fn cookie_match(text: &str) -> Option<(&str, usize)> {
    [
        "-setcookie",
        "--cookie",
        "-cookie",
        "RELEASE_COOKIE",
        "ERL_COOKIE",
    ]
    .into_iter()
    .flat_map(|key| text.match_indices(key))
    .filter_map(|(pos, key)| {
        let before = &text[..pos];
        let left_ok = before
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if !left_ok {
            return None;
        }
        let end = pos + key.len();
        let after = &text[end..];
        let is_env_key = matches!(key, "RELEASE_COOKIE" | "ERL_COOKIE");
        let right_ok = if is_env_key {
            let after_closing_quote = after
                .strip_prefix('"')
                .or_else(|| after.strip_prefix('\''))
                .unwrap_or(after);
            let structured_binding = after.starts_with('=')
                || after.starts_with(':')
                || after_closing_quote.starts_with(':')
                || after_closing_quote.starts_with(',')
                || after_closing_quote.starts_with('=');
            let env_flag_value = preceded_by_env_flag(before)
                && after.starts_with(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '=' | '\'' | '"' | ':' | ',' | ';' | '\\' | ')' | ']' | '}'
                        )
                });
            structured_binding || env_flag_value
        } else {
            after.starts_with(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '=' | '\'' | '"' | ':' | ',' | ';' | '\\' | ')' | ']' | '}'
                    )
            })
        };
        right_ok.then_some((&text[..end], key.len()))
    })
    .min_by_key(|(prefix, _)| prefix.len())
}

fn cookie_prefix(text: &str) -> Option<&str> {
    cookie_match(text).map(|(prefix, _)| prefix)
}

#[derive(Default)]
struct MultilineRedactionState {
    open_quote: Option<char>,
    continue_next_line: bool,
}

impl MultilineRedactionState {
    fn update_from_match(&mut self, prefix: &str, key_len: usize, tail: &str) {
        let key_start = prefix.len().saturating_sub(key_len);
        let value_tail = match prefix[..key_start].chars().next_back() {
            Some(q @ ('\'' | '"')) => tail.strip_prefix(q).unwrap_or(tail),
            _ => tail,
        };
        self.update_from_tail(value_tail);
    }

    fn update_from_tail(&mut self, tail: &str) {
        let mut active: Option<char> = None;
        let mut escaped = false;
        for ch in tail.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' && active.is_some() {
                escaped = true;
                continue;
            }
            match active {
                Some(q) if ch == q => active = None,
                None if ch == '\'' || ch == '"' => active = Some(ch),
                Some(_) | None => {}
            }
        }
        self.open_quote = active;
        let trimmed = tail.trim();
        self.continue_next_line =
            active.is_none() && (trimmed.is_empty() || trimmed == "=" || trimmed.ends_with('\\'));
    }

    fn consume_continuation(&mut self, body: &str) -> bool {
        if let Some(quote) = self.open_quote {
            let mut escaped = false;
            for ch in body.chars() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == quote {
                    self.open_quote = None;
                    break;
                }
            }
            return true;
        }
        if self.continue_next_line {
            self.continue_next_line = false;
            self.update_from_tail(body);
            if self.open_quote.is_none() && !body.trim_end().ends_with('\\') {
                self.continue_next_line = false;
            }
            return true;
        }
        false
    }
}

/// Masks cookie-bearing command fragments in nested options and diagnostics.
#[must_use]
pub fn redact_diagnostic(text: &str) -> String {
    match cookie_prefix(text) {
        Some(prefix) => format!("{prefix}={REDACTED_VALUE}"),
        None => text.to_owned(),
    }
}

/// Scrubs cookie-bearing fragments line-by-line while tracking multiline quoted
/// or line-continued cookie values so continuation lines cannot leak secrets.
#[must_use]
pub fn redact_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut state = MultilineRedactionState::default();
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(rest) => (rest, "\n"),
            None => (line, ""),
        };
        if state.consume_continuation(body) {
            out.push_str(REDACTED_VALUE);
        } else if let Some((prefix, key_len)) = cookie_match(body) {
            state.update_from_match(prefix, key_len, &body[prefix.len()..]);
            out.push_str(prefix);
            out.push('=');
            out.push_str(REDACTED_VALUE);
        } else {
            out.push_str(body);
        }
        out.push_str(newline);
    }
    out
}

/// Preserve opaque output byte-for-byte except for lines containing cookie options
/// or their multiline continuations.
pub(crate) fn write_log(path: impl AsRef<Path>, output: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut writer = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut state = MultilineRedactionState::default();
    for line in output.as_ref().split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        let body = text.strip_suffix('\n').unwrap_or(&text);
        if state.consume_continuation(body) {
            writer.write_all(REDACTED_VALUE.as_bytes())?;
            if line.ends_with(b"\n") {
                writer.write_all(b"\n")?;
            }
        } else if let Some((prefix, key_len)) = cookie_match(body) {
            state.update_from_match(prefix, key_len, &body[prefix.len()..]);
            write!(writer, "{prefix}={REDACTED_VALUE}")?;
            if line.ends_with(b"\n") {
                writer.write_all(b"\n")?;
            }
        } else {
            writer.write_all(line)?;
        }
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|&v| v.to_owned()).collect()
    }

    #[test]
    fn classifies_launch_hints_without_claiming_beam() {
        assert_eq!(
            classify_launch_hint(&s(&["erl", "-noshell"])),
            Some(BeamLaunchHint::Erl)
        );
        assert_eq!(
            classify_launch_hint(&s(&["mix", "test"])),
            Some(BeamLaunchHint::MixTest)
        );
        assert_eq!(
            classify_launch_hint(&s(&["mix", "phx.server"])),
            Some(BeamLaunchHint::MixPhxServer)
        );
        assert_eq!(
            classify_launch_hint(&s(&["_build/prod/rel/my_app/bin/my_app", "start"])),
            Some(BeamLaunchHint::ReleaseScript)
        );
        assert_eq!(classify_launch_hint(&s(&["python3", "app.py"])), None);
    }

    #[test]
    fn fake_executable_named_mix_is_not_confirmed_as_beam() {
        let snaps = vec![ProcessSnapshot {
            pid: 100,
            ppid: Some(1),
            start_ns: Some(10),
            executable: "/tmp/mix".to_owned(),
            argv: s(&["/tmp/mix", "test"]),
        }];
        let report = detect_beam_vms(
            &s(&["mix", "test"]),
            &snaps,
            "macos_xctrace",
            "macos_xctrace",
            None,
            &[],
        )
        .unwrap();
        assert_eq!(report.hint, Some(BeamLaunchHint::MixTest));
        assert!(!report.confirmed);
        assert_eq!(report.control_provenance, "launch_hint_only");
        assert!(report.remediation.is_some());
    }

    #[test]
    fn distinguishes_two_vms_launcher_and_siblings_and_rejects_pid_reuse() {
        let snaps = vec![
            ProcessSnapshot {
                pid: 10,
                ppid: Some(1),
                start_ns: Some(1),
                executable: "/bin/sh".to_owned(),
                argv: s(&["bin/my_app", "start"]),
            },
            ProcessSnapshot {
                pid: 11,
                ppid: Some(10),
                start_ns: Some(2),
                executable: "/nix/store/otp/erts-17.1.3/bin/beam.smp".to_owned(),
                argv: s(&[
                    "beam.smp",
                    "-setcookie",
                    "SUPER_SECRET_1",
                    "-sname",
                    "node1",
                ]),
            },
            ProcessSnapshot {
                pid: 12,
                ppid: Some(10),
                start_ns: Some(3),
                executable: "/nix/store/otp/erts-17.1.3/bin/beam.smp".to_owned(),
                argv: s(&["beam.smp", "--cookie=SUPER_SECRET_2", "-sname", "node2"]),
            },
            ProcessSnapshot {
                pid: 13,
                ppid: Some(10),
                start_ns: Some(4),
                executable: "/usr/bin/epmd".to_owned(),
                argv: s(&["epmd", "-daemon"]),
            },
        ];
        let report = detect_beam_vms(
            &s(&["_build/prod/rel/my_app/bin/my_app", "start"]),
            &snaps,
            "linux_perf",
            "linux_perf",
            None,
            &["RELEASE_COOKIE=NESTED_SECRET started".to_owned()],
        )
        .unwrap();
        assert!(!report.confirmed);
        assert_eq!(report.control_provenance, "image_name_hint_only");
        assert!(report.remediation.is_some());
        assert_eq!(report.vms.len(), 2);
        assert_eq!(report.launcher_pids, vec![10]);
        assert_eq!(report.sibling_pids, vec![13]);
        assert!(!format!("{report:?}").contains("SUPER_SECRET_1"));
        assert!(!format!("{report:?}").contains("SUPER_SECRET_2"));
        assert!(!format!("{report:?}").contains("NESTED_SECRET"));

        // PID reuse conflict must fail explicitly.
        let mut reused = snaps;
        reused.push(ProcessSnapshot {
            pid: 11,
            ppid: Some(1),
            start_ns: Some(999),
            executable: "/bin/other".to_owned(),
            argv: s(&["other"]),
        });
        assert!(matches!(
            detect_beam_vms(&[], &reused, "linux_perf", "linux_perf", None, &[]),
            Err(BeamDetectError::PidReuseConflict { pid: 11, .. })
        ));
    }

    #[test]
    fn redacts_nested_cookies_in_flags_and_env_options() {
        let argv = s(&[
            "erl",
            "-setcookie",
            "alpha",
            "-env",
            "ERL_AFLAGS",
            "-setcookie beta --cookie=gamma",
            "RELEASE_COOKIE=delta",
            "ERL_COOKIE=epsilon",
        ]);
        let redacted = redact_argv(&argv);
        let joined = redacted.join(" ");
        for secret in ["alpha", "beta", "gamma", "delta", "epsilon"] {
            assert!(
                !joined.contains(secret),
                "leaked secret '{secret}' in {joined}"
            );
        }
        assert!(joined.contains(REDACTED_VALUE));
    }

    #[test]
    fn redacts_quoted_and_node_cookie_forms_before_persistence() {
        let argv = s(&[
            "erl",
            "-setcookie",
            "node-secret",
            "--cookie=quoted-secret",
            "-env",
            "RELEASE_COOKIE",
            "release-secret",
            "-eval",
            "application:set_env(x, y, \"-setcookie nested-secret\")",
        ]);
        let safe = safe_command_line(&argv);
        for secret in [
            "node-secret",
            "quoted-secret",
            "release-secret",
            "nested-secret",
        ] {
            assert!(!safe.contains(secret), "leaked {secret} in {safe}");
        }
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::{
        BeamDetectError, ProcessSnapshot, command_contains_cookie_argument, detect_beam_vms,
        redact_argv, redact_diagnostic, redact_lines, write_log,
    };

    #[test]
    fn persisted_logs_preserve_opaque_lines_and_scrub_cookie_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool-errors.log");
        super::write_log(&path, b"ok\xff\n--cookie=canary\nlast").unwrap();
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"ok\xff\n--cookie=[REDACTED]\nlast"
        );
    }

    #[test]
    fn node_and_quoted_cookies_do_not_reach_persisted_text() {
        let args = [
            "erl",
            "-setcookie",
            "worker@host",
            "cookie-canary",
            "-noshell",
        ]
        .map(str::to_owned);
        let safe = redact_argv(&args);
        assert_eq!(safe.last().unwrap(), "-noshell");
        assert!(!safe.join(" ").contains("canary"));
        for diagnostic in [
            "erl -setcookie worker@host cookie-canary",
            "ERL_FLAGS=\"-setcookie 'one two canary'\"",
            "-env RELEASE_COOKIE cookie-canary",
            "--cookie\tsecret-canary",
            "RELEASE_COOKIE='token with spaces canary'",
            "[\"-setcookie\", \"json-canary\"]",
            "'-env' 'RELEASE_COOKIE' 'shell-canary'",
            "sh -c 'erl \"-setcookie\" nested-canary'",
            "\"RELEASE_COOKIE\": \"map-canary\"",
            "--cookie\"tight-canary\"",
        ] {
            let redacted = redact_diagnostic(diagnostic);
            assert!(
                !redacted.contains("canary"),
                "leaked canary from {diagnostic:?} as {redacted:?}"
            );
        }
        assert_eq!(
            redact_diagnostic("foo-cookie=keep-me ERL_COOKIE_FILE=/etc/keep"),
            "foo-cookie=keep-me ERL_COOKIE_FILE=/etc/keep"
        );
        assert_eq!(
            redact_diagnostic("ERL_COOKIE is not configured; fallback enabled"),
            "ERL_COOKIE is not configured; fallback enabled"
        );
        assert_eq!(
            redact_diagnostic("cat ./MY_RELEASE_COOKIE=notes.txt"),
            "cat ./MY_RELEASE_COOKIE=notes.txt"
        );
        assert!(!command_contains_cookie_argument(&[
            "cat".to_owned(),
            "./MY_RELEASE_COOKIE=notes.txt".to_owned(),
        ]));
        assert!(!command_contains_cookie_argument(&[
            "echo".to_owned(),
            "ERL_COOKIE is not configured; fallback enabled".to_owned(),
        ]));
        assert!(command_contains_cookie_argument(&[
            "erl".to_owned(),
            "-setcookie".to_owned(),
            "secret".to_owned(),
        ]));
        assert!(command_contains_cookie_argument(&[
            "env".to_owned(),
            "RELEASE_COOKIE=secret".to_owned(),
            "erl".to_owned(),
        ]));

        let multiline = "--cookie='line1\nsecret-canary'\nnext-safe-line\n";
        let redacted_multi = redact_lines(multiline);
        assert!(!redacted_multi.contains("secret-canary"));
        assert!(redacted_multi.contains("next-safe-line\n"));

        let quoted_flag_single_line =
            "reading file for 'erl' '-setcookie' 'secret-canary'\ntotal allocations: 42\n";
        let redacted_single = redact_lines(quoted_flag_single_line);
        assert!(!redacted_single.contains("secret-canary"));
        assert!(redacted_single.contains("total allocations: 42\n"));

        let quoted_flag_multi = "'-setcookie' 'line1\nsecret-canary'\nnext-safe-line\n";
        let scrubbed_quoted = redact_lines(quoted_flag_multi);
        assert!(!scrubbed_quoted.contains("secret-canary"));
        assert!(scrubbed_quoted.contains("next-safe-line\n"));

        let continued = "erl -setcookie \\\nsecret-canary\nstill-safe\n";
        let redacted_cont = redact_lines(continued);
        assert!(!redacted_cont.contains("secret-canary"));
        assert!(redacted_cont.contains("still-safe\n"));

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("multi.log");
        write_log(&log_path, multiline.as_bytes()).unwrap();
        let written = std::fs::read_to_string(&log_path).unwrap();
        assert!(!written.contains("secret-canary"));
        assert!(written.contains("next-safe-line\n"));
    }

    #[test]
    fn duplicate_pid_without_start_time_and_out_of_order_exec_are_handled() {
        let ambiguous = vec![
            ProcessSnapshot {
                pid: 42,
                ppid: Some(1),
                start_ns: None,
                executable: "/bin/sh".to_owned(),
                argv: vec!["sh".to_owned()],
            },
            ProcessSnapshot {
                pid: 42,
                ppid: Some(1),
                start_ns: None,
                executable: "/usr/bin/other".to_owned(),
                argv: vec!["other".to_owned()],
            },
        ];
        assert!(matches!(
            detect_beam_vms(&[], &ambiguous, "linux_perf", "linux_perf", None, &[]),
            Err(BeamDetectError::PidReuseConflict { pid: 42, .. })
        ));

        let out_of_order = vec![
            ProcessSnapshot {
                pid: 43,
                ppid: Some(1),
                start_ns: Some(50),
                executable: "/opt/erts/bin/beam.smp".to_owned(),
                argv: vec!["beam.smp".to_owned()],
            },
            ProcessSnapshot {
                pid: 43,
                ppid: Some(1),
                start_ns: Some(50),
                executable: "/opt/bin/erl".to_owned(),
                argv: vec!["erl".to_owned()],
            },
        ];
        let report =
            detect_beam_vms(&[], &out_of_order, "linux_perf", "linux_perf", None, &[]).unwrap();
        assert_eq!(report.vms.len(), 1);
        assert_eq!(report.vms[0].image, "/opt/erts/bin/beam.smp");
        assert!(!report.confirmed);
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_beam_proc_exe_link(link: &str) -> bool {
    is_beam_image(link.strip_suffix(" (deleted)").unwrap_or(link))
}

#[cfg(test)]
mod attach_scope {
    use super::*;

    #[test]
    fn a_changed_start_or_disappeared_vm_loses_attribution() {
        let identity = |start: &str| AttachIdentity {
            pid: 123,
            start: start.to_owned(),
            image: "/opt/erts/bin/beam.smp".into(),
            file_identity: Some((1, 2)),
            bound_to_process: true,
        };
        let before = identity("111");
        assert!(
            before
                .evidence(Some(&before))
                .contains("both attach boundaries")
        );
        let unbound = AttachIdentity {
            bound_to_process: false,
            ..identity("111")
        };
        assert!(
            unbound
                .evidence(Some(&unbound))
                .contains("could not be bound directly to the running process")
        );
        assert!(
            before
                .evidence(Some(&identity("222")))
                .contains("unavailable")
        );
        assert!(before.evidence(None).contains("unavailable"));
        assert!(!is_beam_image("/tmp/beam.unrelated.smp"));
        let dir = tempfile::tempdir().unwrap();
        let fake_beam = dir.path().join("beam.smp");
        std::fs::write(&fake_beam, b"\x7fELFnot-an-otp-emulator").unwrap();
        assert!(is_beam_image(&fake_beam.to_string_lossy()));
        assert!(!is_verified_beam_executable(&fake_beam));

        #[cfg(unix)]
        {
            let fifo = dir.path().join("beam.asan.smp");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success());
            assert!(!is_verified_beam_executable(&fifo));
        }

        let marker_beam = dir.path().join("beam.debug.smp");
        std::fs::write(&marker_beam, b"\x7fELF\0erts_internal\0erl_init\0").unwrap();
        assert!(is_verified_beam_executable(&marker_beam));

        let mixed = vec![
            ProcessSnapshot {
                pid: 10,
                ppid: Some(1),
                start_ns: Some(1),
                executable: "/bin/sh".to_owned(),
                argv: vec!["sh".to_owned()],
            },
            ProcessSnapshot {
                pid: 11,
                ppid: Some(10),
                start_ns: Some(2),
                executable: marker_beam.to_string_lossy().into_owned(),
                argv: vec!["beam.debug.smp".to_owned()],
            },
            ProcessSnapshot {
                pid: 20,
                ppid: Some(1),
                start_ns: Some(3),
                executable: "/bin/sh".to_owned(),
                argv: vec!["sh".to_owned()],
            },
            ProcessSnapshot {
                pid: 21,
                ppid: Some(20),
                start_ns: Some(4),
                executable: fake_beam.to_string_lossy().into_owned(),
                argv: vec!["beam.smp".to_owned()],
            },
        ];
        let report = detect_beam_vms(&[], &mixed, "linux_perf", "linux_perf", None, &[]).unwrap();
        assert!(report.confirmed);
        assert_eq!(report.control_provenance, "mixed_verified_and_hint");
        assert!(report.remediation.is_some());
        assert_eq!(report.launcher_pids, vec![10]);
        assert!(report.vms.iter().find(|v| v.pid == 11).unwrap().verified);
        assert!(!report.vms.iter().find(|v| v.pid == 21).unwrap().verified);
        assert!(is_beam_proc_exe_link(
            "/nix/store/abc-reencodarr/erts-17.1.3/bin/beam.smp (deleted)"
        ));
        assert!(!is_beam_image(
            "/nix/store/abc-reencodarr/erts-17.1.3/bin/beam.smp (deleted)"
        ));
        assert!(!is_beam_proc_exe_link("/tmp/sleep (deleted)"));
        assert!(!is_beam_proc_exe_link("/tmp/beam.smp (deleted) (deleted)"));
    }
}
