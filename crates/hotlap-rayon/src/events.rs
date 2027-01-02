use crate::Session;
use serde_json::{Value, json};
use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Additional Rayon observations, separate from the HSTL timing stream.
pub const RAYON_LOG_ENV: &str = "HOTLAP_RAYON_LOG";

/// A shared JSON Lines writer. A failed write is reported on flush.
pub struct EventLog(Mutex<io::Result<BufWriter<File>>>);

impl EventLog {
    /// Opens the configured Rayon event stream, if present.
    ///
    /// # Errors
    /// Returns an error if the configured output cannot be opened.
    pub fn from_env() -> io::Result<Option<Self>> {
        std::env::var_os(RAYON_LOG_ENV)
            .filter(|p| !p.is_empty())
            .map(Self::to_path)
            .transpose()
    }

    /// Opens a fresh event log for one process.
    ///
    /// # Errors
    /// Returns an error when the output cannot be created.
    pub fn to_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(Self(Mutex::new(Ok(BufWriter::new(File::create(path)?)))))
    }

    fn append(&self, event: &Value) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(writer) = &mut *state
            && let Err(error) = writeln!(writer, "{event}")
        {
            *state = Err(error);
        }
    }

    /// Flushes buffered observations.
    ///
    /// # Errors
    /// Reports any earlier write error or a failure to flush the output.
    pub fn flush(&self) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *state {
            Ok(writer) => writer.flush(),
            Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
        }
    }
}

thread_local! {
    static ACTIVE_POOL: Cell<Option<usize>> = const { Cell::new(None) };
}

impl Session {
    pub(crate) fn event(&self, mut event: Value) {
        let Some(log) = &self.events else { return };
        let Some(fields) = event.as_object_mut() else {
            return;
        };
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        fields.insert("unix_ns".into(), json!(time));
        fields.insert("pool_id".into(), json!(self.pool_id));
        fields.insert("tid".into(), json!(hotlap_tokio::worker_tid()));
        fields.insert("pid".into(), json!(std::process::id()));
        if matches!(
            fields["kind"].as_str(),
            Some("worker_start" | "worker_exit" | "job_start" | "job_end")
        ) {
            fields.insert("os".into(), crate::worker_time::sample());
        }
        if fields["kind"] != "pool" {
            fields
                .entry("worker")
                .or_insert_with(|| json!(rayon::current_thread_index()));
        }
        log.append(&event);
    }

    pub(super) fn observe_job(&self) -> Option<JobWindow<'_>> {
        self.events.as_ref()?;
        let key = std::ptr::from_ref(self).addr();
        if ACTIVE_POOL.get() == Some(key) {
            return None;
        }
        let prev = ACTIVE_POOL.replace(Some(key));
        self.event(
            json!({"kind":"job_start","pending":rayon_core::current_thread_has_pending_tasks()}),
        );
        Some(JobWindow(self, prev))
    }
}

pub(super) struct JobWindow<'a>(&'a Session, Option<usize>);

impl Drop for JobWindow<'_> {
    fn drop(&mut self) {
        self.0.event(json!({"kind":"job_end"}));
        ACTIVE_POOL.set(self.1);
    }
}
