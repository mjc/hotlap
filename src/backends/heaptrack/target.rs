//! The recorder's output filename uses the heaptrack shell's PID. Bind PID
//! evidence to the live writer of that shell's FIFO and its executable image.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crate::beam::detect::{is_beam_image, is_verified_beam_executable};
use crate::platform::{ProcessIdentity, read_process_identity};

use super::TargetPidEvidence;

pub(super) fn record<T>(
    prefix: &Path,
    emulator: &Path,
    run: impl FnOnce() -> T,
) -> (T, TargetPidEvidence) {
    let Ok(task) = fs::read_link("/proc/thread-self") else {
        return (run(), TargetPidEvidence::default());
    };
    let Ok(image_metadata) = fs::metadata(emulator) else {
        return (run(), TargetPidEvidence::default());
    };
    let launched_by = Path::new("/proc").join(task);
    std::thread::scope(|scope| {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let observer = std::thread::Builder::new().spawn_scoped(scope, move || {
            let mut evidence = TargetPidEvidence::default();
            loop {
                observe(
                    &launched_by,
                    prefix,
                    emulator,
                    &image_metadata,
                    &mut evidence,
                );
                if matches!(evidence, TargetPidEvidence::Ambiguous)
                    || stopped.recv_timeout(Duration::from_millis(5))
                        != Err(RecvTimeoutError::Timeout)
                {
                    return evidence;
                }
            }
        });
        let result = run();
        drop(stop);
        let evidence = observer.ok().and_then(|worker| worker.join().ok());
        (result, evidence.unwrap_or_default())
    })
}

fn children(task: &Path) -> impl Iterator<Item = u32> {
    let list = fs::read_to_string(task.join("children")).unwrap_or_default();
    list.split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect::<Vec<_>>()
        .into_iter()
}

fn observe(
    launched_by: &Path,
    prefix: &Path,
    emulator: &Path,
    image_metadata: &fs::Metadata,
    evidence: &mut TargetPidEvidence,
) {
    for recorder_pid in children(launched_by) {
        let recorder = PathBuf::from(format!("/proc/{recorder_pid}"));
        if !is_recorder_for(&recorder, prefix) {
            continue;
        }
        let fifo_path = PathBuf::from(format!("/tmp/heaptrack_fifo{recorder_pid}"));
        let Ok(fifo) = fs::symlink_metadata(&fifo_path) else {
            continue;
        };
        if !fifo.file_type().is_fifo() {
            continue;
        }
        // Heaptrack launches the client directly from its shell. A process
        // outside that launch boundary cannot establish target PID evidence.
        for pid in children(&recorder.join(format!("task/{recorder_pid}"))) {
            if let Some((identity, image)) = profiled_beam_writer(pid, &fifo_path, &fifo) {
                let exe = PathBuf::from(format!("/proc/{pid}/exe"));
                if image == emulator
                    && fs::metadata(exe).is_ok_and(|actual| same_inode(&actual, image_metadata))
                {
                    evidence.observe(&identity);
                } else if is_verified_beam_executable(&image) {
                    evidence.invalidate();
                }
            }
        }
    }
}

fn is_recorder_for(proc_dir: &Path, prefix: &Path) -> bool {
    let Ok(command) = fs::read(proc_dir.join("cmdline")) else {
        return false;
    };
    let mut args = command
        .split(|byte| *byte == 0)
        .skip_while(|arg| *arg != b"--record-only");
    args.next().is_some()
        && args.next() == Some(b"-o")
        && args.next() == Some(prefix.as_os_str().as_encoded_bytes())
}

fn profiled_beam_writer(
    pid: u32,
    fifo_path: &Path,
    fifo: &fs::Metadata,
) -> Option<(ProcessIdentity, PathBuf)> {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let identity = read_process_identity(pid)?;
    let image = fs::read_link(proc_dir.join("exe")).ok()?;
    if !image.to_str().is_some_and(is_beam_image) {
        return None;
    }
    // /proc exposes the original exec environment, even after the preload
    // constructor removes these variables from the running program's environment.
    let environment = fs::read(proc_dir.join("environ")).ok()?;
    if !environment.split(|byte| *byte == 0).any(|entry| {
        entry.strip_prefix(b"DUMP_HEAPTRACK_OUTPUT=")
            == Some(fifo_path.as_os_str().as_encoded_bytes())
    }) {
        return None;
    }
    let maps = fs::read_to_string(proc_dir.join("maps")).ok()?;
    if !maps.lines().any(|line| {
        line.split_whitespace().nth(5).is_some_and(|path| {
            Path::new(path).file_name() == Some(OsStr::new("libheaptrack_preload.so"))
        })
    }) {
        return None;
    }
    let has_fifo = fs::read_dir(proc_dir.join("fd")).ok()?.flatten().any(|fd| {
        fs::metadata(fd.path()).is_ok_and(|opened| {
            same_inode(&opened, fifo) && is_write_fd(&proc_dir.join("fdinfo").join(fd.file_name()))
        })
    });
    // Check the actual live image and guard against exit, exec and PID reuse
    // while inspecting multiple procfs entries.
    (has_fifo && identity.matches_live() && fs::read_link(proc_dir.join("exe")).ok()? == image)
        .then_some((identity, image))
}

fn is_write_fd(path: &Path) -> bool {
    let Ok(details) = fs::read_to_string(path) else {
        return false;
    };
    details
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
        .is_some_and(|flags| flags & 0o3 != 0)
}

fn same_inode(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}
