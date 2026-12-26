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
}

impl AttachIdentity {
    #[cfg(target_os = "linux")]
    pub(crate) fn observe(pid: u32) -> Option<Self> {
        let process = crate::platform::read_process_identity(pid)?;
        let image = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let image = image.to_str()?.to_owned();
        (is_beam_image(&image) && process.matches_live()).then(|| Self {
            pid,
            start: format!("boot ticks {}", process.start_ticks),
            image,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn observe(pid: u32) -> Option<Self> {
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
        is_beam_image(image).then(|| Self {
            pid,
            start: start.to_owned(),
            image: image.to_owned(),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn observe(_: u32) -> Option<Self> {
        None
    }

    pub(crate) fn evidence(&self, after: Option<&Self>) -> String {
        if after == Some(self) {
            format!(
                "BEAM image observed at both attach boundaries for PID {} (start {}). Native samples cover OS threads.",
                self.pid, self.start
            )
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

/// Returns `true` only for verified BEAM emulator images (`beam`, `beam.smp`, `beam.debug.smp`).
#[must_use]
pub fn is_beam_image(executable: &str) -> bool {
    let name = basename(executable);
    matches!(
        name,
        "beam" | "beam.smp" | "beam.debug.smp" | "beam.asan.smp"
    )
}

/// Detects confirmed BEAM VMs from process snapshots without modifying workloads or probing
/// remote/distribution endpoints. Rejects PID reuse conflicts across snapshots.
///
/// # Errors
/// Returns [`BeamDetectError::PidReuseConflict`] if two snapshots share a PID with different
/// start timestamps.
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
        if let Some(prev) = by_pid.get(&snap.pid)
            && prev.start_ns != snap.start_ns
        {
            return Err(BeamDetectError::PidReuseConflict {
                pid: snap.pid,
                first_start_ns: prev.start_ns,
                second_start_ns: snap.start_ns,
            });
        }
        by_pid.insert(snap.pid, snap);
    }

    let mut vms = Vec::new();
    let mut vm_pids = BTreeSet::new();
    let mut launcher_set = BTreeSet::new();

    for snap in by_pid.values() {
        if !is_beam_image(&snap.executable) {
            continue;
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
                launcher_set.insert(parent.pid);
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
        });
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
    let confirmed = !vms.is_empty();
    let remediation = if confirmed {
        None
    } else if hint.is_some() {
        Some(
            "launch command looked like BEAM, but no confirmed beam/beam.smp image was observed"
                .to_owned(),
        )
    } else {
        None
    };

    Ok(BeamDetectionReport {
        vms,
        launcher_pids,
        sibling_pids,
        hint,
        confirmed,
        requested_backend: requested_backend.to_owned(),
        actual_backend: actual_backend.to_owned(),
        fallback_reason: fallback_reason.map(|r| redact_diagnostic(&r)),
        control_provenance: if confirmed {
            "confirmed_beam_image".to_owned()
        } else if hint.is_some() {
            "launch_hint_only".to_owned()
        } else {
            "no_beam_signal".to_owned()
        },
        remediation,
        redacted_diagnostics: diagnostics.iter().map(|d| redact_diagnostic(d)).collect(),
    })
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

// Once a command has been flattened into text, nested quotes and token
// boundaries cannot be recovered reliably. Omit the remainder of that field.
fn cookie_prefix(text: &str) -> Option<&str> {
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
        let end = pos + key.len();
        text[end..]
            .starts_with(|c: char| c == '=' || c.is_whitespace())
            .then_some(&text[..end])
    })
    .min_by_key(|prefix| prefix.len())
}

/// Masks cookie-bearing command fragments in nested options and diagnostics.
#[must_use]
pub fn redact_diagnostic(text: &str) -> String {
    match cookie_prefix(text) {
        Some(prefix) => format!("{prefix}={REDACTED_VALUE}"),
        None => text.to_owned(),
    }
}

/// Preserve opaque output byte-for-byte except for lines containing cookie options.
pub(crate) fn write_log(path: impl AsRef<Path>, output: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut writer = std::io::BufWriter::new(std::fs::File::create(path)?);
    for line in output.as_ref().split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        if let Some(prefix) = cookie_prefix(&text) {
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
        assert!(report.confirmed);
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
    use super::{redact_argv, redact_diagnostic};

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
        ] {
            assert!(!redact_diagnostic(diagnostic).contains("canary"));
        }
    }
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
        };
        let before = identity("111");
        assert!(
            before
                .evidence(Some(&before))
                .contains("both attach boundaries")
        );
        assert!(
            before
                .evidence(Some(&identity("222")))
                .contains("unavailable")
        );
        assert!(before.evidence(None).contains("unavailable"));
        assert!(!is_beam_image("/tmp/beam.unrelated.smp"));
    }
}
