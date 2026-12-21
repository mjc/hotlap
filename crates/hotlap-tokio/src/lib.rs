//! Opt-in Tokio runtime hook crate that records `(os_tid, start_unix_ns, end_unix_ns, task_id, label)`
//! poll intervals (and optional task lifecycle events) to `HOTLAP_STITCH_LOG` so Hot Lap can
//! stitch Tokio tasks directly inside OS worker-thread flamegraph stacks (`xctrace` on macOS)
//! and summarize per-poll latency tails without `console-subscriber` gRPC overhead.
//!
//! Compile your target application with `RUSTFLAGS="--cfg tokio_unstable"` to enable Tokio's
//! `on_task_spawn`, `on_task_terminate`, `on_before_task_poll`, and `on_after_task_poll` hooks.
//!
//! Note: Tokio's `current_thread` `block_on` root future bypasses `run_task` and its hooks (it uses
//! the `ParkThread` waker directly), so inter-poll idle time on `block_on` roots never inflates
//! task timing records.
//!
//! When storing a [`TaskStitchRecorder`] in a `static OnceLock<TaskStitchRecorder>`, call
//! [`TaskStitchRecorder::flush`] explicitly during shutdown because `Drop` does not run on
//! process exit.

#[cfg(tokio_unstable)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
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
    lifecycle_events: bool,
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
struct TaskIdBuf {
    bytes: [u8; 20],
    len: usize,
}

#[cfg(tokio_unstable)]
impl std::fmt::Write for TaskIdBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let src = s.as_bytes();
        let end = self.len.checked_add(src.len()).ok_or(std::fmt::Error)?;
        if end > self.bytes.len() {
            return Err(std::fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(src);
        self.len = end;
        Ok(())
    }
}

#[cfg(tokio_unstable)]
fn task_id_u64(id: tokio::task::Id) -> u64 {
    use std::fmt::Write as _;
    let mut buf = TaskIdBuf {
        bytes: [0; 20],
        len: 0,
    };
    if write!(buf, "{id}").is_ok()
        && let Ok(text) = std::str::from_utf8(&buf.bytes[..buf.len])
    {
        return text.parse::<u64>().unwrap_or(0);
    }
    0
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
            lifecycle_events: false,
        })
    }

    /// Enables optional `spawn` and `terminate` JSONL lifecycle records alongside poll intervals.
    ///
    /// Disabled by default so existing poll-only `HOTLAP_STITCH_LOG` consumers stay unchanged.
    #[must_use]
    pub fn with_lifecycle_events(mut self, enabled: bool) -> Self {
        self.lifecycle_events = enabled;
        self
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

    /// Flushes buffered interval and lifecycle records to disk.
    ///
    /// Call this explicitly during shutdown when storing the recorder in a
    /// `static OnceLock<TaskStitchRecorder>`, because `Drop` does not run on process exit.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the writer lock is poisoned or flushing fails.
    pub fn flush(&self) -> io::Result<()> {
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
        guard.flush()
    }

    /// Installs `on_task_spawn`, `on_task_terminate`, `on_before_task_poll`, and
    /// `on_after_task_poll` hooks on `builder`.
    ///
    /// Requires compiling with `RUSTFLAGS="--cfg tokio_unstable"`.
    #[cfg(tokio_unstable)]
    pub fn install<'a>(
        &self,
        builder: &'a mut tokio::runtime::Builder,
    ) -> &'a mut tokio::runtime::Builder {
        let emit_lifecycle = self.lifecycle_events;
        let spawn_labels = Arc::clone(&self.labels);
        let spawn_writer = emit_lifecycle.then(|| Arc::clone(&self.writer));
        let terminate_labels = Arc::clone(&self.labels);
        let terminate_writer = emit_lifecycle.then(|| Arc::clone(&self.writer));
        let before_labels = Arc::clone(&self.labels);
        let after_writer = Arc::clone(&self.writer);

        builder
            .on_task_spawn(move |meta| {
                let id = task_id_u64(meta.id());
                let loc = meta.spawned_at();
                let label = format!("{}:{}:{}", loc.file(), loc.line(), loc.column());
                if let Some(writer) = &spawn_writer {
                    let tid = current_os_tid();
                    let ts_ns = unix_ns_now();
                    let escaped = escape_json_str(&label);
                    if let Ok(mut guard) = writer.lock() {
                        let _ = writeln!(
                            guard,
                            r#"{{"kind":"spawn","tid":{tid},"ts_ns":{ts_ns},"task_id":{id},"label":"{escaped}"}}"#
                        );
                    }
                }
                if let Ok(mut guard) = spawn_labels.lock() {
                    guard.entry(id).or_insert(label);
                }
            })
            .on_task_terminate(move |meta| {
                let id = task_id_u64(meta.id());
                if id != 0
                    && let Ok(mut guard) = terminate_labels.lock()
                {
                    guard.remove(&id);
                }
                if let Some(writer) = &terminate_writer {
                    let tid = current_os_tid();
                    let ts_ns = unix_ns_now();
                    if let Ok(mut guard) = writer.lock() {
                        let _ = writeln!(
                            guard,
                            r#"{{"kind":"terminate","tid":{tid},"ts_ns":{ts_ns},"task_id":{id}}}"#
                        );
                    }
                }
            })
            .on_before_task_poll(move |meta| {
                let id = task_id_u64(meta.id());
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
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_dir(label: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("hotlap-tokio-{label}-{}-{seq}", std::process::id()))
    }

    #[test]
    fn creates_log_and_flushes_cleanly() {
        let dir = unique_temp_dir("basic");
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        recorder.register_label(7, "worker_task");
        recorder.flush().expect("flush recorder");
        assert_eq!(recorder.path(), log_path);
        assert!(log_path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_returns_error_when_writer_lock_is_poisoned() {
        let dir = unique_temp_dir("poison");
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let clone = recorder.clone();
        let _ = std::thread::spawn(move || {
            let _guard = clone.writer.lock().expect("lock writer");
            panic!("poison writer lock");
        })
        .join();
        assert!(recorder.flush().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(tokio_unstable)]
    #[test]
    fn installs_hooks_and_records_poll_interval() {
        let dir = unique_temp_dir("poll");
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        rt.block_on(async {
            let task = tokio::spawn(async {
                tokio::task::yield_now().await;
            });
            let id = task_id_u64(task.id());
            recorder.register_label(id, "db\u{8}query\u{1f}");
            task.await.expect("spawned task");
            recorder.register_label(id, "late");
            assert!(recorder.labels.lock().unwrap().is_empty());
        });
        drop(rt);
        recorder.flush().expect("flush recorder");
        let contents = std::fs::read_to_string(&log_path).expect("read stitch log");
        assert!(contents.contains(r#"db\u0008query\u001f"#), "{contents}");
        assert!(
            contents.contains("\"start_ns\"") && contents.contains("\"end_ns\""),
            "expected recorded interval JSONL, got: {contents}"
        );
        assert!(
            !contents.contains("\"kind\":\"spawn\""),
            "lifecycle events should be opt-in: {contents}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(tokio_unstable)]
    #[test]
    fn records_optional_lifecycle_events_without_block_on_inflation() {
        let dir = unique_temp_dir("lifecycle");
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_lifecycle_events(true);
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        rt.block_on(async {
            // Park and wake the root block_on future via ParkThread (no tokio::time feature).
            let mut woken = false;
            std::future::poll_fn(|cx| {
                if woken {
                    return std::task::Poll::Ready(());
                }
                woken = true;
                let waker = cx.waker().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    waker.wake();
                });
                std::task::Poll::Pending
            })
            .await;
            let task = tokio::spawn(async {
                tokio::task::yield_now().await;
            });
            task.await.expect("spawned task");
        });
        drop(rt);
        recorder.flush().expect("flush recorder");
        let contents = std::fs::read_to_string(&log_path).expect("read stitch log");
        let lines: Vec<&str> = contents.lines().collect();
        let spawns = lines
            .iter()
            .filter(|l| l.contains(r#""kind":"spawn""#))
            .count();
        let terminates = lines
            .iter()
            .filter(|l| l.contains(r#""kind":"terminate""#))
            .count();
        let polls = lines
            .iter()
            .filter(|l| l.contains(r#""start_ns":"#) && l.contains(r#""end_ns":"#))
            .count();
        assert_eq!(spawns, 1, "expected exactly 1 spawned task: {contents}");
        assert_eq!(terminates, 1, "expected exactly 1 terminate: {contents}");
        assert!(polls >= 2, "expected yield_now polls: {contents}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
