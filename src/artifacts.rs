use std::path::{Path, PathBuf};

pub const RUN_JSON: &str = "run.json";
pub const CAPTURE_JSON: &str = "capture.json";
pub const STDOUT_LOG: &str = "stdout.log";
pub const STDERR_LOG: &str = "stderr.log";
pub const COMMAND_TXT: &str = "command.txt";
pub const STACKS_FOLDED: &str = "stacks.folded";
pub const STACKS_STITCHED_FOLDED: &str = "stacks.stitched.folded";
pub const STACKS_TASKS_BUSY_FOLDED: &str = "stacks.tasks.busy.folded";
pub const STACKS_TASKS_SCHEDULED_FOLDED: &str = "stacks.tasks.scheduled.folded";
pub const FLAMEGRAPH_SVG: &str = "flamegraph.svg";
pub const SUMMARY_TXT: &str = "summary.txt";
pub const SUMMARY_JSON: &str = "summary.json";
pub const TOOL_ERRORS_LOG: &str = "tool-errors.log";

fn write_atomic_beam_invalidation_marker(beam: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const PAYLOAD: &[u8] = b"BEAM sidecar join invalidated; replacement run has not completed.\n";

    let pid = std::process::id();
    let marker = beam.join("join-status.txt");
    for _ in 0..64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = beam.join(format!(".join-status.tmp.{pid}.{seq}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(PAYLOAD).and_then(|()| file.flush()) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                drop(file);
                if let Err(err) = std::fs::rename(&tmp, &marker) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate temporary BEAM join-status marker file",
    ))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactLayout {
    root: PathBuf,
}

impl ArtifactLayout {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Creates the run directory and removes artifacts from any previous run.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created or an old artifact
    /// cannot be removed. Unrelated files in the directory are preserved.
    pub fn prepare(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        // Only the join marker belongs to the parent run. Never traverse a
        // user-supplied symlink or recursively delete an existing subdirectory.
        let beam = self.root.join("beam");
        if beam.is_dir() && !beam.is_symlink() {
            // Publish the invalidation marker via a fresh inode and atomic rename
            // so a pre-existing symlink, FIFO, or hard-linked file at join-status.txt
            // is never opened, blocked on, or truncated in place.
            write_atomic_beam_invalidation_marker(&beam)?;
        }
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with("profile.raw.")
                && !matches!(
                    name,
                    RUN_JSON
                        | CAPTURE_JSON
                        | STDOUT_LOG
                        | STDERR_LOG
                        | COMMAND_TXT
                        | STACKS_FOLDED
                        | "stacks.beam.samples.folded"
                        | "stacks.beam.reductions.folded"
                        | crate::summary::rayon_views::STACKS_RAYON_WORKERS_FOLDED
                        | crate::summary::rayon_views::STACKS_RAYON_QUEUE_FOLDED
                        | crate::summary::rayon_views::STACKS_RAYON_CRITICAL_FOLDED
                        | STACKS_STITCHED_FOLDED
                        | STACKS_TASKS_BUSY_FOLDED
                        | STACKS_TASKS_SCHEDULED_FOLDED
                        | FLAMEGRAPH_SVG
                        | SUMMARY_TXT
                        | SUMMARY_JSON
                        | TOOL_ERRORS_LOG
                        | "xctrace-target.pid"
                        | "offcpu-target.pid"
                )
            {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn run_json(&self) -> PathBuf {
        self.root.join(RUN_JSON)
    }

    #[must_use]
    pub fn capture_json(&self) -> PathBuf {
        self.root.join(CAPTURE_JSON)
    }

    #[must_use]
    pub fn stdout_log(&self) -> PathBuf {
        self.root.join(STDOUT_LOG)
    }

    #[must_use]
    pub fn stderr_log(&self) -> PathBuf {
        self.root.join(STDERR_LOG)
    }

    #[must_use]
    pub fn command_txt(&self) -> PathBuf {
        self.root.join(COMMAND_TXT)
    }

    #[must_use]
    pub fn raw_profile(&self, extension: &str) -> PathBuf {
        self.root.join(format!("profile.raw.{extension}"))
    }

    #[must_use]
    pub fn stacks_folded(&self) -> PathBuf {
        self.root.join(STACKS_FOLDED)
    }

    #[must_use]
    pub fn stacks_stitched_folded(&self) -> PathBuf {
        self.root.join(STACKS_STITCHED_FOLDED)
    }

    #[must_use]
    pub fn stacks_tasks_busy_folded(&self) -> PathBuf {
        self.root.join(STACKS_TASKS_BUSY_FOLDED)
    }

    #[must_use]
    pub fn stacks_tasks_scheduled_folded(&self) -> PathBuf {
        self.root.join(STACKS_TASKS_SCHEDULED_FOLDED)
    }

    #[must_use]
    pub fn flamegraph_svg(&self) -> PathBuf {
        self.root.join(FLAMEGRAPH_SVG)
    }

    #[must_use]
    pub fn summary_txt(&self) -> PathBuf {
        self.root.join(SUMMARY_TXT)
    }

    #[must_use]
    pub fn summary_json(&self) -> PathBuf {
        self.root.join(SUMMARY_JSON)
    }

    #[must_use]
    pub fn tool_errors_log(&self) -> PathBuf {
        self.root.join(TOOL_ERRORS_LOG)
    }

    #[must_use]
    pub fn standard_manifest_artifacts(&self) -> Vec<PathBuf> {
        vec![
            self.run_json(),
            self.stdout_log(),
            self.stderr_log(),
            self.command_txt(),
            self.summary_txt(),
            self.summary_json(),
            self.tool_errors_log(),
        ]
    }
}
