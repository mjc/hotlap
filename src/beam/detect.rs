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
    ) || (name.starts_with("beam.")
        && Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("smp")))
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

/// Redacts Erlang/Elixir cookies and sensitive environment tokens from argv before any
/// manifest or diagnostic write.
#[must_use]
pub fn redact_argv(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut redact_next = false;
    for arg in argv {
        if redact_next {
            out.push(REDACTED_VALUE.to_owned());
            redact_next = false;
            continue;
        }
        if is_cookie_flag(arg) {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        out.push(redact_diagnostic(arg));
    }
    out
}

/// Redacts cookies embedded in flags, env assignments, and nested option strings.
#[must_use]
pub fn redact_diagnostic(text: &str) -> String {
    let mut result = text.to_owned();
    for key in [
        "-setcookie=",
        "--cookie=",
        "-cookie=",
        "RELEASE_COOKIE=",
        "ERL_COOKIE=",
    ] {
        result = redact_key_value_token(&result, key);
    }
    for flag in ["-setcookie ", "--cookie ", "-cookie "] {
        result = redact_flag_value_token(&result, flag);
    }
    result
}

fn redact_key_value_token(input: &str, key: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(key) {
        let prefix_end = idx + key.len();
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        let val_end = after
            .find(|c: char| c.is_whitespace() || c == '\'' || c == '"' || c == ',' || c == ';')
            .unwrap_or(after.len());
        out.push_str(REDACTED_VALUE);
        rest = &after[val_end..];
    }
    out.push_str(rest);
    out
}

fn redact_flag_value_token(input: &str, flag: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(flag) {
        let prefix_end = idx + flag.len();
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        let trimmed_len = after.len() - after.trim_start().len();
        out.push_str(&after[..trimmed_len]);
        let value_start = &after[trimmed_len..];
        let val_end = value_start
            .find(|c: char| c.is_whitespace() || c == '\'' || c == '"' || c == ',' || c == ';')
            .unwrap_or(value_start.len());
        out.push_str(REDACTED_VALUE);
        rest = &value_start[val_end..];
    }
    out.push_str(rest);
    out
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
}
