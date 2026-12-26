//! `BeamAsm` JIT map parsing, `+JPperf` safety gating, frame-pointer coverage checks,
//! and code-generation epoch verification for source locations.

use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::beam::capture::{BeamCodeEpoch, SidecarReadError, read_bounded_line};
use crate::beam::symbols::{ParsedBeamSymbol, parse_beam_symbol};

pub const MAX_PERF_MAP_LINE_BYTES: usize = 64 * 1024;
pub const MAX_PERF_MAP_ENTRIES: usize = 500_000;
pub const MAX_PERF_MAP_BYTES: u64 = 64 * 1024 * 1024;

/// Observed `+JPperf` / `+JMsingle` state from argv or BEAM flag environment variables.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JpPerfMode {
    /// Not enabled; `BeamAsm` uses default W^X mappings and writes no `perf-<pid>.map`.
    Disabled,
    /// Explicitly enabled by the user; enables single-mapped writable+executable JIT memory (`+JMsingle`).
    EnabledWithWxRisk,
    /// Conflicting or unverified flags (for example `+JPperf` without an explicit value).
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JpPerfGateReport {
    pub mode: JpPerfMode,
    pub single_mapped_wx: bool,
    pub silent_enable_allowed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

/// Evaluates explicit `+JPperf` / `+JMsingle` launch settings without ever enabling them.
#[must_use]
pub fn evaluate_jpperf_gate(argv: &[String], env_flags: &[(&str, &str)]) -> JpPerfGateReport {
    let mut enabled = false;
    let mut disabled = false;
    let mut single_mapped = false;
    let mut unknown = false;

    let mut inspect_tokens = |tokens: &[String]| {
        let mut iter = tokens.iter().map(String::as_str);
        while let Some(tok) = iter.next() {
            match tok {
                "+JPperf" => match iter.next() {
                    Some("true" | "dump" | "map") => enabled = true,
                    Some("false") => disabled = true,
                    Some("fp" | "no_fp") => {}
                    _ => unknown = true,
                },
                "+JMsingle" => match iter.next() {
                    Some("true") => single_mapped = true,
                    Some("false") => {}
                    _ => unknown = true,
                },
                _ => {
                    if let Some(rest) = tok.strip_prefix("+JPperf=") {
                        match rest {
                            "true" | "dump" | "map" => enabled = true,
                            "false" => disabled = true,
                            "fp" | "no_fp" => {}
                            _ => unknown = true,
                        }
                    } else if let Some(rest) = tok.strip_prefix("+JMsingle=") {
                        match rest {
                            "true" => single_mapped = true,
                            "false" => {}
                            _ => unknown = true,
                        }
                    } else if tok == "+JPperfbranch" {
                        unknown = true;
                    }
                }
            }
        }
    };

    inspect_tokens(argv);
    for (name, value) in env_flags {
        if matches!(
            *name,
            "ERL_FLAGS" | "ERL_AFLAGS" | "ERL_ZFLAGS" | "ELIXIR_ERL_OPTIONS"
        ) {
            let split: Vec<String> = value.split_whitespace().map(ToOwned::to_owned).collect();
            inspect_tokens(&split);
        }
    }

    let (mode, warnings, remediation) = if unknown || (enabled && disabled) {
        (
            JpPerfMode::Unknown,
            vec!["ambiguous or unverified +JPperf / +JMsingle flags detected".to_owned()],
            Some(
                "pass an explicit '+JPperf true' or '+JPperf false' only in controlled runs"
                    .to_owned(),
            ),
        )
    } else if enabled {
        let mut w = vec![
            "+JPperf true enables single-mapped writable+executable JIT memory (+JMsingle); Hot Lap never enables it automatically".to_owned(),
        ];
        if !single_mapped {
            w.push("OTP implies +JMsingle true when +JPperf true is active".to_owned());
        }
        (JpPerfMode::EnabledWithWxRisk, w, None)
    } else {
        (
            JpPerfMode::Disabled,
            Vec::new(),
            Some(
                "default OTP JIT emits no perf-<pid>.map; use hotlap_beam for portable symbols or explicitly opt into '+JPperf true' in an isolated environment".to_owned(),
            ),
        )
    };

    JpPerfGateReport {
        mode,
        single_mapped_wx: enabled || single_mapped,
        silent_enable_allowed: false,
        warnings,
        remediation,
    }
}

/// Returns the explicit perf artifact directory, or `/tmp` when no override was supplied.
/// Ambiguous and relative settings need a recorded dump path to establish the directory.
pub(crate) fn jpperf_directory(
    argv: &[String],
    env_flags: &[(&str, &str)],
) -> Option<std::path::PathBuf> {
    fn directories<'a>(tokens: impl IntoIterator<Item = &'a str>) -> impl Iterator<Item = &'a str> {
        let mut tokens = tokens.into_iter();
        std::iter::from_fn(move || {
            for token in tokens.by_ref() {
                if token == "+JPperfdirectory" {
                    return Some(tokens.next().unwrap_or_default());
                }
            }
            None
        })
    }

    let mut dirs = directories(argv.iter().map(String::as_str)).chain(
        env_flags
            .iter()
            .flat_map(|(_, flags)| directories(flags.split_whitespace())),
    );
    let first = Path::new(dirs.next().unwrap_or("/tmp"));
    (first.is_absolute() && dirs.all(|dir| Path::new(dir) == first)).then(|| first.to_owned())
}

/// One symbol entry parsed from a Linux `perf-<pid>.map` file written by `BeamAsm`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamPerfMapEntry {
    pub start_addr: u64,
    pub size: u64,
    pub symbol: ParsedBeamSymbol,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BeamPerfMapIndex {
    entries: Vec<BeamPerfMapEntry>,
    prefix_max_end: Vec<u64>,
    pub skipped_lines: usize,
    pub truncated_tail_dropped: bool,
}

impl BeamPerfMapIndex {
    /// Resolves an instruction pointer strictly within `[start_addr, start_addr + size)`.
    #[must_use]
    pub fn resolve(&self, addr: u64) -> Option<(&BeamPerfMapEntry, u64)> {
        let idx = self.entries.partition_point(|e| e.start_addr <= addr);
        if idx == 0 || self.prefix_max_end[idx - 1] <= addr {
            return None;
        }
        // perf maps have no timestamps or generation IDs. Return the sole
        // containing range and reject addresses covered by multiple ranges.
        let mut matched: Option<&BeamPerfMapEntry> = None;
        let mut i = idx;
        while i > 0 {
            i -= 1;
            if self.prefix_max_end[i] <= addr {
                break;
            }
            let entry = &self.entries[i];
            if addr
                .checked_sub(entry.start_addr)
                .is_some_and(|off| off < entry.size)
            {
                if matched.is_some() {
                    return None;
                }
                matched = Some(entry);
            }
        }
        matched.map(|entry| (entry, addr - entry.start_addr))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod map_ambiguity_tests {
    use super::{SourceEpochError, read_beam_perf_map_reader, verify_code_epoch};
    use crate::beam::capture::BeamCodeEpoch;

    #[test]
    fn overlapping_map_ranges_are_not_resolved() {
        let map =
            read_beam_perf_map_reader(b"1000 100 first/1\n1080 100 second/1\n".as_slice(), &[], 8)
                .expect("valid map");
        assert!(map.resolve(0x1090).is_none());
        assert_eq!(
            map.resolve(0x1010)
                .map(|(entry, _)| entry.symbol.display.as_str()),
            Some("first/1")
        );

        let nested =
            read_beam_perf_map_reader(b"1000 100 first/1\n1080 10 second/1\n".as_slice(), &[], 8)
                .expect("valid map");
        assert!(nested.resolve(0x1085).is_none());
        assert_eq!(
            nested
                .resolve(0x10a0)
                .map(|(entry, off)| (entry.symbol.display.as_str(), off)),
            Some(("first/1", 0xa0))
        );
    }

    #[test]
    fn absent_digests_never_verify_source_epoch() {
        let expected = BeamCodeEpoch {
            module: "demo".into(),
            version: None,
            md5_hex: None,
        };
        let actual = expected.clone();
        assert!(matches!(
            verify_code_epoch(&expected, &actual),
            Err(SourceEpochError::MissingDigest { .. })
        ));
    }
}

/// Streams a Linux `perf-<pid>.map` file without `mmap` and normalizes `BeamAsm` symbols.
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, line-length, or entry-count limits.
pub fn read_beam_perf_map_path(
    path: &Path,
    app_prefixes: &[&str],
) -> Result<BeamPerfMapIndex, SidecarReadError> {
    let file = File::open(path).map_err(|err| SidecarReadError::Io(err.to_string()))?;
    read_beam_perf_map_reader(file, app_prefixes, MAX_PERF_MAP_ENTRIES)
}

/// Streams a `perf-<pid>.map` from any [`Read`] source with explicit line and entry bounds.
///
/// # Errors
/// Returns [`SidecarReadError`] on I/O, line-length, or entry-count limits.
pub fn read_beam_perf_map_reader<R: Read>(
    reader: R,
    app_prefixes: &[&str],
    max_entries: usize,
) -> Result<BeamPerfMapIndex, SidecarReadError> {
    let mut buf = BufReader::new(reader);
    let mut line_buf = Vec::new();
    let mut entries = Vec::new();
    let mut skipped_lines = 0_usize;
    let mut line_no = 0_usize;
    let mut bytes_read = 0_u64;
    let mut truncated_tail_dropped = false;

    loop {
        line_buf.clear();
        let read_len = read_bounded_line(
            &mut buf,
            &mut line_buf,
            MAX_PERF_MAP_LINE_BYTES,
            line_no + 1,
        )?;
        if read_len == 0 {
            break;
        }
        line_no += 1;
        bytes_read =
            bytes_read
                .checked_add(read_len as u64)
                .ok_or(SidecarReadError::TooManyBytes {
                    limit: MAX_PERF_MAP_BYTES,
                })?;
        if bytes_read > MAX_PERF_MAP_BYTES {
            return Err(SidecarReadError::TooManyBytes {
                limit: MAX_PERF_MAP_BYTES,
            });
        }
        let has_nl = line_buf.ends_with(b"\n");
        while line_buf.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
            line_buf.pop();
        }
        if line_buf.is_empty() {
            continue;
        }
        if !has_nl {
            truncated_tail_dropped = true;
            break;
        }
        let Ok(line) = std::str::from_utf8(&line_buf) else {
            skipped_lines += 1;
            continue;
        };
        if let Some(entry) = parse_perf_map_line(line, app_prefixes) {
            if entries.len() >= max_entries {
                return Err(SidecarReadError::TooManyRecords { limit: max_entries });
            }
            entries.push(entry);
        } else {
            skipped_lines += 1;
        }
    }
    entries.sort_by_key(|e| (e.start_addr, e.size));
    let mut prefix_max_end = Vec::with_capacity(entries.len());
    let mut max_end = 0_u64;
    for entry in &entries {
        max_end = max_end.max(entry.start_addr.saturating_add(entry.size));
        prefix_max_end.push(max_end);
    }
    Ok(BeamPerfMapIndex {
        entries,
        prefix_max_end,
        skipped_lines,
        truncated_tail_dropped,
    })
}

fn parse_perf_map_line(line: &str, app_prefixes: &[&str]) -> Option<BeamPerfMapEntry> {
    let (start_addr, size, raw_sym) = crate::perfdata::jit::perf_map_fields(line)?;
    let normalized = normalize_beam_jit_name(raw_sym);
    (!normalized.is_empty()).then(|| BeamPerfMapEntry {
        start_addr,
        size,
        symbol: parse_beam_symbol(normalized, app_prefixes),
    })
}

pub(crate) fn normalize_beam_jit_name(name: &str) -> &str {
    name.strip_prefix('$').unwrap_or(name)
}

/// Coverage summary for frame-pointer unwinding across observed native samples.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FramePointerCoverage {
    pub total_samples: u64,
    pub unwound_to_root: u64,
    pub truncated_at_jit: u64,
    pub unknown_samples: u64,
    pub ratio_unwound: f64,
    pub sufficient_for_call_chains: bool,
}

#[must_use]
pub fn evaluate_frame_pointer_coverage(
    total_samples: u64,
    unwound_to_root: u64,
    truncated_at_jit: u64,
    unknown_samples: u64,
) -> FramePointerCoverage {
    let ratio = if total_samples == 0 {
        0.0
    } else {
        #[allow(clippy::cast_precision_loss)]
        let r = unwound_to_root.min(total_samples) as f64 / total_samples as f64;
        r
    };
    FramePointerCoverage {
        total_samples,
        unwound_to_root,
        truncated_at_jit,
        unknown_samples,
        ratio_unwound: ratio,
        sufficient_for_call_chains: total_samples > 0 && ratio >= 0.85,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceEpochError {
    ModuleMismatch {
        expected: String,
        found: String,
    },
    VersionMismatch {
        expected: Option<String>,
        found: Option<String>,
    },
    DigestMismatch {
        expected: Option<String>,
        found: Option<String>,
    },
    MissingDigest {
        expected: Option<String>,
        found: Option<String>,
    },
}

impl fmt::Display for SourceEpochError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModuleMismatch { expected, found } => {
                write!(
                    f,
                    "source module mismatch: expected '{expected}', found '{found}'"
                )
            }
            Self::VersionMismatch { expected, found } => {
                write!(
                    f,
                    "hot-reload code version mismatch: expected {expected:?}, found {found:?}"
                )
            }
            Self::DigestMismatch { expected, found } => {
                write!(
                    f,
                    "code MD5 digest mismatch: expected {expected:?}, found {found:?}"
                )
            }
            Self::MissingDigest { expected, found } => {
                write!(
                    f,
                    "source epoch cannot be verified without both code MD5 digests: expected {expected:?}, found {found:?}"
                )
            }
        }
    }
}

impl std::error::Error for SourceEpochError {}

/// Ensures a source-location lookup matches the exact loaded BEAM module generation.
///
/// # Errors
/// Returns [`SourceEpochError`] when module name, version, or MD5 digest disagrees.
pub fn verify_code_epoch(
    expected: &BeamCodeEpoch,
    actual: &BeamCodeEpoch,
) -> Result<(), SourceEpochError> {
    if expected.module != actual.module {
        return Err(SourceEpochError::ModuleMismatch {
            expected: expected.module.clone(),
            found: actual.module.clone(),
        });
    }
    if expected.version != actual.version {
        return Err(SourceEpochError::VersionMismatch {
            expected: expected.version.clone(),
            found: actual.version.clone(),
        });
    }
    let expected_digest = expected
        .md5_hex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let actual_digest = actual
        .md5_hex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if expected_digest.is_none() || actual_digest.is_none() {
        return Err(SourceEpochError::MissingDigest {
            expected: expected.md5_hex.clone(),
            found: actual.md5_hex.clone(),
        });
    }
    if expected_digest != actual_digest {
        return Err(SourceEpochError::DigestMismatch {
            expected: expected.md5_hex.clone(),
            found: actual.md5_hex.clone(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod jpperf_gate_tests {
    use super::*;

    #[test]
    fn rejects_unsupported_jpperf_all_flag_as_unknown() {
        let report_space =
            evaluate_jpperf_gate(&["erl".into(), "+JPperf".into(), "all".into()], &[]);
        assert_eq!(report_space.mode, JpPerfMode::Unknown);
        assert!(!report_space.single_mapped_wx);

        let report_eq = evaluate_jpperf_gate(&["erl".into(), "+JPperf=all".into()], &[]);
        assert_eq!(report_eq.mode, JpPerfMode::Unknown);
        assert!(!report_eq.single_mapped_wx);
    }
}
