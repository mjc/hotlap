//! Policy and validation for explicitly consented local BEAM sidecars.

use serde_json::Value;
use std::path::Path;

use crate::backends::{BackendResult, ProfileResult};
use crate::cli::ProfileKind;
use std::io::Read;

/// Checks that a sidecar destination is local, fresh, and private before the
/// native recorder starts the workload. The exporter is responsible for
/// creating the file inside this already-private directory.
///
/// # Errors
/// Returns an error when the request is not a supported fresh local launch,
/// or when the parent directory is missing, shared, or owned by another user.
pub fn preflight_destination(
    path: &Path,
    kind: ProfileKind,
    has_command: bool,
) -> BackendResult<()> {
    if !matches!(
        kind,
        ProfileKind::Cpu
            | ProfileKind::Async
            | ProfileKind::Memory
            | ProfileKind::Offcpu
            | ProfileKind::Latency
    ) {
        return Err("BEAM sidecar evidence is unavailable for this profile kind".into());
    }
    if !has_command {
        return Err(
            "--beam-sidecar requires a launched workload or a verified live BEAM attach target"
                .into(),
        );
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err("--beam-sidecar must use a normalized local path without '..'".into());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let metadata = std::fs::metadata(parent)?;
    if !metadata.is_dir() {
        return Err(format!(
            "BEAM sidecar parent is not a directory: {}",
            parent.display()
        )
        .into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = rustix::process::geteuid().as_raw();
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(
                "--beam-sidecar parent directory must be owned by the current user with mode 0700"
                    .into(),
            );
        }
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(format!(
            "BEAM sidecar destination already exists and is not fresh: {}",
            path.display()
        )
        .into()),
    }
}

const INVALIDATED_JOIN_MARKER: &[u8] =
    b"BEAM sidecar join invalidated; replacement run has not completed.\n";

fn is_invalidated_join_marker(path: &Path) -> bool {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let mut buf = Vec::new();
    file.take(128).read_to_end(&mut buf).is_ok() && buf == INVALIDATED_JOIN_MARKER
}

fn dir_has_only_invalidated_marker(dir: &Path) -> std::io::Result<bool> {
    let mut count = 0_usize;
    let mut only_marker = false;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        count += 1;
        if count > 1 {
            return Ok(false);
        }
        only_marker =
            entry.file_name() == "join-status.txt" && is_invalidated_join_marker(&entry.path());
    }
    Ok(count == 1 && only_marker)
}

/// Read only the file explicitly requested by the user. Keep native evidence
/// usable even when the exporter was absent or produced incomplete records.
pub(crate) fn join_after_recording(
    path: &Path,
    result: &ProfileResult,
    attach: Option<u32>,
) -> BackendResult<String> {
    let dir = result.layout.root().join("beam");
    let has_capture = dir.join("capture.json").is_file();
    if dir.is_symlink()
        || (dir.exists()
            && !has_capture
            && std::fs::read_dir(&dir)?.next().is_some()
            && !dir_has_only_invalidated_marker(&dir)?)
    {
        return Err("BEAM output directory is already occupied".into());
    }
    if dir.join("capture.json").exists() {
        let capture = crate::capture::CaptureRecord::read_from_path(&dir.join("capture.json"))?;
        if capture.record_target != "beam_sidecar" {
            return Err("unrelated capture in BEAM output directory".into());
        }
        crate::artifacts::ArtifactLayout::new(dir.clone()).prepare()?;
    }
    let status = match try_join(path, result, attach, &dir) {
        Ok(note) => note,
        Err(error) => format!("BEAM sidecar evidence unavailable. {error}"),
    };
    std::fs::create_dir_all(&dir)?;
    let marker = dir.join("join-status.txt");
    if is_invalidated_join_marker(&marker) {
        std::fs::remove_file(&marker)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .and_then(|mut file| std::io::Write::write_all(&mut file, status.as_bytes()))?;
    Ok(status)
}

fn try_join(
    path: &Path,
    result: &ProfileResult,
    attach: Option<u32>,
    dir: &Path,
) -> BackendResult<String> {
    if !path.is_file() {
        return Err("the configured exporter did not create its file".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err("export file is not private to the current user".into());
        }
    }
    let report = crate::beam::report::analyze_beam_sidecar_reader(
        file,
        &[],
        crate::beam::capture::SidecarLimits::default(),
    )?;
    if !report.has_header
        || !report.has_footer
        || report.truncated_tail_dropped
        || report.identity_gaps > 0
    {
        return Err("incomplete BEAM boundaries, identity or timestamps".into());
    }
    let pid = report.node.os_pid.ok_or("missing BEAM PID")?;
    if attach.is_some() || result.manifest.command.is_empty() {
        if attach != Some(pid) {
            return Err("BEAM attach lifetime could not be verified".into());
        }
    } else {
        let pids = observed_native_pids(result)?;
        if pids.len() != 1 || !pids.contains(&pid) {
            return Err("native recording does not identify exactly this sidecar OS PID".into());
        }
    }
    let start = result.manifest.started_at_unix_ms;
    let end = result
        .manifest
        .ended_at_unix_ms
        .ok_or("native recording has no end timestamp")?;
    let begin = report.start_wall_ns.ok_or("missing BEAM start clock")? / 1_000_000;
    let finish = report.end_wall_ns.ok_or("missing BEAM end clock")? / 1_000_000;
    if u128::from(begin) < start || u128::from(finish) > end {
        return Err("BEAM wall-clock window is outside the native recording".into());
    }
    crate::beam::report::write_beam_artifacts(&report, dir, &format!("{start}-beam"), start)?;
    Ok(format!(
        "BEAM sidecar joined to native PID {pid}.\n{}",
        report.text()
    ))
}

fn observed_native_pids(result: &ProfileResult) -> BackendResult<std::collections::BTreeSet<u32>> {
    let root = result.layout.root();
    let mut pids = std::collections::BTreeSet::new();
    for name in ["xctrace-target.pid", "offcpu-target.pid"] {
        let xctrace_pid = root.join(name);
        if !xctrace_pid.is_file() {
            continue;
        }
        pids.insert(
            std::fs::read_to_string(xctrace_pid)?
                .trim()
                .parse::<u32>()?,
        );
    }
    if result.manifest.actual_backend == crate::manifest::BackendName::MacosMallocHistory {
        let mut prefix = Vec::new();
        std::fs::File::open(result.layout.raw_profile("malloc_history"))?
            .take(4096)
            .read_to_end(&mut prefix)?;
        let pid = heap_vm_pid(&String::from_utf8_lossy(&prefix))
            .ok_or("allocation history does not identify a BEAM VM")?;
        pids.insert(pid);
    }
    if result.manifest.actual_backend == crate::manifest::BackendName::Heaptrack
        && result.manifest.artifacts.iter().any(|p| {
            p.file_name().and_then(|n| n.to_str())
                == Some(crate::backends::heaptrack::TARGET_PID_FILE)
        })
    {
        let pid_path = root.join(crate::backends::heaptrack::TARGET_PID_FILE);
        pids.insert(read_verified_heaptrack_pid(&pid_path)?);
    }
    let summary_path = root.join("summary.json");
    if summary_path.is_file() {
        let value: Value = serde_json::from_slice(&std::fs::read(summary_path)?)?;
        if let Some(values) = value
            .get("profile")
            .and_then(|v| v.get("beam_pids"))
            .and_then(Value::as_array)
        {
            for pid in values {
                pids.insert(u32::try_from(
                    pid.as_u64()
                        .ok_or("profile.beam_pids contains a non-number")?,
                )?);
            }
        }
    }
    Ok(pids)
}

fn read_verified_heaptrack_pid(path: &Path) -> BackendResult<u32> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err("heaptrack target PID artifact is not a regular file".into());
    }
    let mut raw = Vec::new();
    file.take(32).read_to_end(&mut raw)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| "heaptrack target PID artifact is not valid UTF-8")?;
    let digits = text
        .strip_suffix('\n')
        .ok_or("heaptrack target PID artifact missing trailing newline")?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("heaptrack target PID artifact is invalid".into());
    }
    let pid = digits.parse::<u32>()?;
    if pid == 0 {
        return Err("heaptrack target PID must be positive".into());
    }
    Ok(pid)
}

fn heap_vm_pid(header: &str) -> Option<u32> {
    let process = header
        .lines()
        .take_while(|line| *line != "----")
        .find_map(|line| line.strip_prefix("Process:"))?;
    let (image, pid) = process.trim().strip_suffix(']')?.rsplit_once(" [")?;
    if !super::detect::is_beam_image(image) {
        return None;
    }
    pid.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::ArtifactLayout;
    use crate::backends::{ProfileCompletion, ProfileResult, WorkloadOutcome};
    use crate::cli::{PerfCallGraph, PerfEvent};
    use crate::manifest::{BackendName, RequestedControls, RunManifest};
    use crate::symbols::SymbolizerKind;

    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn heap_identity_comes_from_target_header_only() {
        assert_eq!(
            heap_vm_pid("Process:         beam.smp [54009]\n----\n"),
            Some(54009)
        );
        assert_eq!(
            heap_vm_pid("Process: sh [90]\nParent Process: beam.smp [3]\n----\n"),
            None
        );
        assert_eq!(heap_vm_pid("----\nProcess: beam.smp [123]\n"), None);
    }

    fn private_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hotlap-beam-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }

    fn result(root: PathBuf) -> ProfileResult {
        ProfileResult {
            layout: ArtifactLayout::new(root),
            manifest: RunManifest {
                name: None,
                command: vec!["erl".into()],
                cwd: PathBuf::from("/tmp"),
                profile_kind: ProfileKind::Cpu,
                requested_backend: BackendName::Fake,
                actual_backend: BackendName::Fake,
                fallback_reason: None,
                platform: "linux".into(),
                started_at_unix_ms: 1000,
                ended_at_unix_ms: Some(2000),
                exit_status: Some(7),
                requested_controls: RequestedControls {
                    frequency: 997,
                    event: PerfEvent::Default,
                    call_graph: PerfCallGraph::Dwarf,
                    symbols: true,
                    symbolizer: SymbolizerKind::RustAddr2line,
                    duration_secs: 1,
                },
                measurement: None,
                record_target: "command".into(),
                duration_secs: Some(1),
                tool_versions: Vec::new(),
                artifacts: Vec::new(),
                diagnostics: Vec::new(),
            },
            completion: ProfileCompletion {
                recorder_status: Some(7),
                workload: WorkloadOutcome::Completed(7),
                cancellation_signal: None,
            },
        }
    }

    #[test]
    fn accepts_fresh_private_launch_destination() {
        let dir = private_dir();
        let path = dir.join("export.jsonl");
        assert!(preflight_destination(&path, ProfileKind::Cpu, true).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_attach_and_existing_destination() {
        let dir = private_dir();
        let path = dir.join("export.jsonl");
        assert!(preflight_destination(&path, ProfileKind::Cpu, false).is_err());
        std::fs::write(&path, b"").unwrap();
        assert!(preflight_destination(&path, ProfileKind::Cpu, true).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn command_parser_carries_explicit_sidecar_policy() {
        let parsed = crate::cli::Cli::parse_from([
            "hotlap",
            "cpu",
            "--beam-sidecar",
            "/tmp/private/beam.jsonl",
            "--",
            "erl",
        ]);
        let invocation = parsed.command.profile_invocation().unwrap();
        assert_eq!(
            invocation.beam_sidecar.as_deref(),
            Some(Path::new("/tmp/private/beam.jsonl"))
        );
        assert_eq!(invocation.command, ["erl"]);
    }

    #[test]
    fn join_rejects_changed_incarnation_even_with_matching_pid() {
        let json = concat!(
            r#"{"schema_version":1,"kind":"header","os_pid":37,"exec_incarnation":"one","monotonic_ns":-30}"#,
            "\n",
            r#"{"schema_version":1,"kind":"footer","os_pid":37,"exec_incarnation":"two","monotonic_ns":-20}"#,
            "\n",
        );
        let error = crate::beam::report::analyze_beam_sidecar_reader(
            json.as_bytes(),
            &[],
            crate::beam::capture::SidecarLimits::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("incarnations"));
    }

    #[test]
    fn missing_exporter_is_reported_without_changing_native_status() {
        let out = private_dir();
        let sidecar = out.join("sidecar.jsonl");
        let result = result(out.join("run"));
        let status = join_after_recording(&sidecar, &result, None).unwrap();
        assert!(status.contains("did not create its file"));
        assert_eq!(result.completion.workload, WorkloadOutcome::Completed(7));
        assert!(result.layout.root().join("beam/join-status.txt").is_file());
        std::fs::remove_dir_all(out).unwrap();
    }

    #[test]
    fn replaces_parent_invalidation_marker_with_and_without_capture() {
        let out = private_dir();
        let sidecar = out.join("sidecar.jsonl");
        let result = result(out.join("run"));
        let beam = result.layout.root().join("beam");
        std::fs::create_dir_all(&beam).unwrap();

        // Empty beam/ dir invalidated by parent ArtifactLayout::prepare() (no capture.json).
        result.layout.prepare().unwrap();
        let status = join_after_recording(&sidecar, &result, None).unwrap();
        assert!(status.contains("did not create its file"));
        assert!(
            std::fs::read_to_string(beam.join("join-status.txt"))
                .unwrap()
                .contains("did not create its file")
        );

        // Unrelated non-invalidation join-status.txt without capture.json stays rejected.
        let err = join_after_recording(&sidecar, &result, None).unwrap_err();
        assert!(err.to_string().contains("already occupied"));

        // Prior beam_sidecar capture invalidated by parent prepare() can be replaced.
        let mut capture = crate::capture::CaptureRecord::from_legacy_manifest(&result.manifest);
        capture.record_target = "beam_sidecar".into();
        capture.write_to_path(&beam.join("capture.json")).unwrap();
        result.layout.prepare().unwrap();
        let status = join_after_recording(&sidecar, &result, None).unwrap();
        assert!(status.contains("did not create its file"));
        assert!(
            std::fs::read_to_string(beam.join("join-status.txt"))
                .unwrap()
                .contains("did not create its file")
        );
        std::fs::remove_dir_all(out).unwrap();
    }

    #[test]
    fn heaptrack_pid_requires_manifest_artifact_and_strict_format() {
        let out = private_dir();
        let mut res = result(out.join("run"));
        std::fs::create_dir_all(res.layout.root()).unwrap();
        res.manifest.actual_backend = BackendName::Heaptrack;
        let pid_path = res
            .layout
            .root()
            .join(crate::backends::heaptrack::TARGET_PID_FILE);
        std::fs::write(&pid_path, b"4242\n").unwrap();

        // Unlisted file is ignored (never trusted without backend artifact provenance).
        assert!(observed_native_pids(&res).unwrap().is_empty());

        res.manifest.artifacts.push(pid_path.clone());
        let pids = observed_native_pids(&res).unwrap();
        assert_eq!(pids.into_iter().collect::<Vec<_>>(), vec![4242]);

        for invalid in [
            b"04242\n".as_slice(),
            b"4242".as_slice(),
            b"4242 extra\n".as_slice(),
            b"0\n".as_slice(),
        ] {
            std::fs::write(&pid_path, invalid).unwrap();
            assert!(observed_native_pids(&res).is_err());
        }

        #[cfg(unix)]
        {
            let target = out.join("real.pid");
            std::fs::write(&target, b"4242\n").unwrap();
            std::fs::remove_file(&pid_path).unwrap();
            std::os::unix::fs::symlink(&target, &pid_path).unwrap();
            assert!(observed_native_pids(&res).is_err());
        }
        std::fs::remove_dir_all(out).unwrap();
    }
}
