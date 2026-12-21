//! Opt-in Tokio runtime hook crate that records `(os_tid, start_unix_ns, end_unix_ns, task_id, label)`
//! poll intervals to `HOTLAP_STITCH_LOG` so Hot Lap can stitch Tokio tasks directly inside OS
//! worker-thread flamegraph stacks (`xctrace` on macOS).
//!
//! Compile your target application with `RUSTFLAGS="--cfg tokio_unstable"` to enable Tokio's
//! `on_task_spawn`, `on_before_task_poll`, and `on_after_task_poll` runtime hooks.

#[cfg(tokio_unstable)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(tokio_unstable)]
use std::time::{SystemTime, UNIX_EPOCH};

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";

#[derive(Clone)]
pub struct TaskStitchRecorder {
    writer: Arc<Mutex<BufWriter<File>>>,
    labels: Arc<Mutex<HashMap<u64, String>>>,
    path: PathBuf,
}

#[cfg(tokio_unstable)]
thread_local! {
    static ACTIVE_POLLS: RefCell<Vec<(u64, u128, String)>> = const { RefCell::new(Vec::new()) };
}

#[cfg(tokio_unstable)]
fn unix_ns_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(tokio_unstable)]
fn current_os_tid() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let mut tid = 0_u64;
        // SAFETY: pthread_threadid_np(0, &mut tid) queries the calling thread's Mach thread ID.
        unsafe {
            libc::pthread_threadid_np(0, &mut tid);
        }
        tid
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: SYS_gettid takes no arguments and returns the calling thread's kernel TID.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        u64::try_from(tid).unwrap_or(0)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

#[cfg(tokio_unstable)]
fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                use std::fmt::Write as _;
                write!(out, "\\u{:04x}", u32::from(c)).expect("writing to a string cannot fail");
            }
            c => out.push(c),
        }
    }
    out
}

impl TaskStitchRecorder {
    /// Opens the path specified by `HOTLAP_STITCH_LOG`, returning `Ok(None)` when unset or empty.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the log file cannot be created.
    pub fn from_env() -> std::io::Result<Option<Self>> {
        let Some(raw) = std::env::var_os(STITCH_LOG_ENV) else {
            return Ok(None);
        };
        let path = PathBuf::from(raw);
        if path.as_os_str().is_empty() {
            return Ok(None);
        }
        Self::to_path(path).map(Some)
    }

    /// Creates a stitch recorder writing JSONL poll intervals to `path`.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if `path` cannot be created.
    pub fn to_path(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(&path)?;
        Ok(Self {
            writer: Arc::new(Mutex::new(BufWriter::new(file))),
            labels: Arc::new(Mutex::new(HashMap::new())),
            path,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Labels subsequent polls of a live task spawned on the instrumented runtime.
    pub fn register_label(&self, task_id: u64, label: impl Into<String>) {
        if let Ok(mut guard) = self.labels.lock()
            && let Some(current) = guard.get_mut(&task_id)
        {
            *current = label.into();
        }
    }

    /// Flushes buffered interval records to disk.
    pub fn flush(&self) {
        if let Ok(mut guard) = self.writer.lock() {
            let _ = guard.flush();
        }
    }

    /// Installs `on_task_spawn`, `on_before_task_poll`, and `on_after_task_poll` hooks on `builder`.
    ///
    /// Requires compiling with `RUSTFLAGS="--cfg tokio_unstable"`.
    #[cfg(tokio_unstable)]
    pub fn install<'a>(
        &self,
        builder: &'a mut tokio::runtime::Builder,
    ) -> &'a mut tokio::runtime::Builder {
        let spawn_labels = Arc::clone(&self.labels);
        let terminate_labels = Arc::clone(&self.labels);
        let before_labels = Arc::clone(&self.labels);
        let after_writer = Arc::clone(&self.writer);

        builder
            .on_task_spawn(move |meta| {
                let id = meta.id().to_string().parse::<u64>().unwrap_or(0);
                let loc = meta.spawned_at();
                let label = format!("{}:{}:{}", loc.file(), loc.line(), loc.column());
                if let Ok(mut guard) = spawn_labels.lock() {
                    guard.entry(id).or_insert(label);
                }
            })
            .on_task_terminate(move |meta| {
                if let Ok(id) = meta.id().to_string().parse::<u64>()
                    && let Ok(mut guard) = terminate_labels.lock()
                {
                    guard.remove(&id);
                }
            })
            .on_before_task_poll(move |meta| {
                let id = meta.id().to_string().parse::<u64>().unwrap_or(0);
                let loc = meta.spawned_at();
                let label = before_labels
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&id).cloned())
                    .unwrap_or_else(|| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
                ACTIVE_POLLS.with(|stack| stack.borrow_mut().push((id, unix_ns_now(), label)));
            })
            .on_after_task_poll(move |_meta| {
                let end_ns = unix_ns_now();
                if let Some((task_id, start_ns, label)) =
                    ACTIVE_POLLS.with(|stack| stack.borrow_mut().pop())
                    && end_ns >= start_ns
                {
                    let tid = current_os_tid();
                    let escaped = escape_json_str(&label);
                    if let Ok(mut guard) = after_writer.lock() {
                        let _ = writeln!(
                            guard,
                            r#"{{"tid":{tid},"start_ns":{start_ns},"end_ns":{end_ns},"task_id":{task_id},"label":"{escaped}"}}"#
                        );
                    }
                }
            })
    }
}

impl Drop for TaskStitchRecorder {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_log_and_registers_labels() {
        let dir = std::env::temp_dir().join(format!("hotlap-tokio-test-{}", std::process::id()));
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        recorder.register_label(7, "worker_task");
        recorder.flush();
        assert_eq!(recorder.path(), log_path);
        assert!(log_path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(tokio_unstable)]
    #[test]
    fn installs_hooks_and_records_poll_interval() {
        let dir =
            std::env::temp_dir().join(format!("hotlap-tokio-unstable-test-{}", std::process::id()));
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        rt.block_on(async {
            let task = tokio::spawn(async {
                tokio::task::yield_now().await;
            });
            let id = task.id().to_string().parse().unwrap();
            recorder.register_label(id, "db\u{8}query\u{1f}");
            task.await.expect("spawned task");
            recorder.register_label(id, "late");
            assert!(recorder.labels.lock().unwrap().is_empty());
        });
        drop(rt);
        recorder.flush();
        let contents = std::fs::read_to_string(&log_path).expect("read stitch log");
        assert!(contents.contains(r#"db\u0008query\u001f"#), "{contents}");
        assert!(
            contents.contains("\"start_ns\"") && contents.contains("\"end_ns\""),
            "expected recorded interval JSONL, got: {contents}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
