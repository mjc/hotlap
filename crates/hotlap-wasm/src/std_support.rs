//! Host-side `std` conveniences: a file sink and a monotonic clock.
//!
//! Enabled by the optional `std` feature; the default build stays
//! `no_std` + `alloc`.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use crate::Clock;
use crate::recorder::Sink;

/// [`Sink`] backed by a [`File`].
///
/// Write errors are latched instead of propagated because the shared [`Sink`]
/// contract is infallible; check [`FileSink::failed`] after writing.
pub struct FileSink {
    file: File,
    failed: bool,
}

impl FileSink {
    /// Creates (or truncates) `path`, creating parent directories as needed.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if a directory or the file cannot be
    /// created.
    pub fn create(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self {
            file: File::create(path)?,
            failed: false,
        })
    }

    /// Returns true when an earlier write failed.
    #[must_use]
    pub const fn failed(&self) -> bool {
        self.failed
    }

    /// Flushes buffered bytes to the operating system.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if the flush fails.
    pub fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Sink for FileSink {
    fn write_all(&mut self, bytes: &[u8]) {
        if !self.failed && self.file.write_all(bytes).is_err() {
            self.failed = true;
        }
    }
}

/// Monotonic nanosecond clock for host tests and tools.
pub struct StdClock {
    base: Instant,
}

impl StdClock {
    /// Starts the clock at the current instant.
    #[must_use]
    pub fn new() -> Self {
        Self {
            base: Instant::now(),
        }
    }

    /// Nanoseconds elapsed since construction, saturating at `u64::MAX`.
    #[must_use]
    pub fn now_ns(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

impl Default for StdClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for StdClock {
    fn now_ns(&self) -> u64 {
        Self::now_ns(self)
    }
}
