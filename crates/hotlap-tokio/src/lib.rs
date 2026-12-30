//! Opt-in Tokio instrumentation crate that records `(os_tid, start_unix_ns, end_unix_ns, task_id, label)`
//! poll intervals (and optional task lifecycle events) in a compact append-only little-endian binary
//! stream (`HSTL` v2) to `HOTLAP_STITCH_LOG`. Hot Lap reads the stream to stitch Tokio tasks
//! directly inside OS worker-thread flamegraph stacks (`xctrace` on macOS) and summarize per-poll
//! latency tails without `console-subscriber` gRPC overhead.
//!
//! On stable Rust with default features (`runtime-metrics`), wrap futures directly with
//! [`TaskStitchRecorder::instrument`] or spawn them with `TaskStitchRecorder::spawn` to capture
//! poll intervals (including `block_on` root futures and nested futures) without unstable compiler
//! flags. Use `runtime_metrics` to snapshot Tokio runtime and worker metrics to
//! `HOTLAP_RUNTIME_METRICS_LOG`.
//!
//! Enable the optional `tracing` feature to capture tracing spans into the same `HSTL` v2 stream
//! via `layer` or `layer_from_env`.
//!
//! For runtime-wide automatic task hooks without wrapping individual futures, enable the optional
//! `runtime-hooks` feature and compile your target application with
//! `RUSTFLAGS="--cfg tokio_unstable"` to call `TaskStitchRecorder::install`, which registers
//! `on_task_spawn`, `on_task_terminate`, `on_before_task_poll`, and `on_after_task_poll`.
//!
//! For high-RPS latency-only captures that do not need per-poll OS flamegraph stitching, enable
//! zero-disk summary mode via [`TaskStitchRecorder::with_summary_only`] or
//! `HOTLAP_STITCH_MODE=summary`.
//!
//! When storing a [`TaskStitchRecorder`] in a `static OnceLock<TaskStitchRecorder>`, call
//! [`TaskStitchRecorder::flush`] explicitly during shutdown because `Drop` does not run on
//! process exit.

#[cfg(all(feature = "runtime-hooks", not(tokio_unstable)))]
compile_error!(
    "hotlap-tokio feature `runtime-hooks` requires compiling with `--cfg tokio_unstable` (e.g. `RUSTFLAGS=\"--cfg tokio_unstable\"`). For stable Rust without unstable flags, use default features with `TaskStitchRecorder::instrument` / `spawn` / `runtime_metrics`."
);

#[cfg(feature = "metrics-sampler")]
pub mod runtime_metrics;
#[cfg(feature = "metrics-sampler")]
pub use runtime_metrics::{
    RuntimeMetricsGuard, RuntimeMetricsRecorder, RuntimeMetricsSnapshot, WorkerMetricsSnapshot,
};

#[cfg(feature = "tracing")]
pub mod tracing_layer;
#[cfg(feature = "tracing")]
pub use tracing_layer::{HotlapTracingLayer, layer, layer_from_env};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, hash_map::Entry};
use std::fs::File;
use std::future::Future;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use std::time::Instant;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "rayon-jobs")]
mod jobs;
#[cfg(feature = "rayon-jobs")]
pub use jobs::{JobLabel, worker_tid};

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";
pub const STITCH_MODE_ENV: &str = "HOTLAP_STITCH_MODE";
pub const RUNTIME_METRICS_LOG_ENV: &str = "HOTLAP_RUNTIME_METRICS_LOG";

const HSTL_MAGIC: &[u8; 4] = b"HSTL";
const HSTL_VERSION: u8 = 2;
const HSTL_HEADER_LEN: usize = 32;

const HSTL_FLAG_INSTRUMENTED_FUTURES: u8 = 1 << 0;
#[cfg(feature = "tracing")]
const HSTL_FLAG_TRACING_SPANS: u8 = 1 << 1;
#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
const HSTL_FLAG_RUNTIME_HOOKS: u8 = 1 << 2;

const TAG_LABEL_DEF: u8 = 1;
// Typed definitions keep provenance out of the hot poll path. The payload
// matches LABEL_DEF, including when a future and job share a display label.
const TAG_RAYON_LABEL_DEF: u8 = 9;
const TAG_POLL_WIDE: u8 = 3;
#[cfg(any(
    feature = "rayon-jobs",
    all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    )
))]
const TAG_SPAWN: u8 = 4;
const TAG_TID_DEF: u8 = 5;
#[cfg(any(
    feature = "rayon-jobs",
    all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    )
))]
const TAG_TERMINATE: u8 = 6;
const TAG_POLL_CHUNK_16: u8 = 7;
const TAG_SUMMARY_SNAPSHOT: u8 = 8;

const LABEL_SHARDS: usize = 16;
#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
const TLS_LABEL_CACHE_SLOTS: usize = 64;
#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
const TLS_LOC_CACHE_SLOTS: usize = 64;
#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
const TLS_TASK_ID_CACHE_SLOTS: usize = 64;
const RING_CAP: usize = 1024;
const RING_MASK: usize = RING_CAP - 1;
const MAX_RING_START_TICKS: u64 = (1_u64 << 48) - 1;

/// Shared histogram geometry matching `hotlap::backends::task_stitch`.
const EXACT_SPILL_THRESHOLD: usize = 512;
const LOG_HIST_LINEAR: usize = 32;
const LOG_HIST_SUB_BUCKETS: usize = 32;
const LOG_HIST_MIN_EXP: u32 = 5;
const LOG_HIST_MAX_EXP: u32 = 44;
const LOG_HIST_BUCKETS: usize = LOG_HIST_LINEAR
    + ((LOG_HIST_MAX_EXP - LOG_HIST_MIN_EXP + 1) as usize) * LOG_HIST_SUB_BUCKETS
    + 1;

const SUMMARY_LONG_THRESHOLDS_NS: [u64; 3] = [1_000_000, 5_000_000, 10_000_000];

static NEXT_SINK_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
fn monotonic_timebase() -> (u32, u32) {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }
    let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
    // SAFETY: `mach_timebase_info` writes the host monotonic tick-to-ns ratio into `info`.
    let rc = unsafe { mach_timebase_info(&raw mut info) };
    if rc == 0 && info.numer > 0 && info.denom > 0 {
        (info.numer, info.denom)
    } else {
        (1, 1)
    }
}

#[cfg(not(target_os = "macos"))]
const fn monotonic_timebase() -> (u32, u32) {
    (1, 1)
}

#[cfg(target_os = "macos")]
#[inline]
fn raw_monotonic_ticks() -> u64 {
    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
    }
    // SAFETY: `mach_absolute_time` is a thread-safe Darwin commpage counter read.
    unsafe { mach_absolute_time() }
}

#[cfg(target_os = "linux")]
#[inline]
fn raw_monotonic_ticks() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime(CLOCK_MONOTONIC, &mut ts)` writes a valid `timespec` via vDSO.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts);
    }
    u64::try_from(ts.tv_sec)
        .unwrap_or(0)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(u64::try_from(ts.tv_nsec).unwrap_or(0))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[inline]
fn raw_monotonic_ticks_from(base: Instant) -> u64 {
    u64::try_from(base.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[inline]
fn ticks_to_ns_u64(ticks: u64, numer: u32, denom: u32) -> u64 {
    if numer == denom {
        ticks
    } else {
        let scaled = (u128::from(ticks) * u128::from(numer)) / u128::from(denom);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

#[inline]
fn ticks_to_ns_u128(ticks: u64, numer: u32, denom: u32) -> u128 {
    if numer == denom {
        u128::from(ticks)
    } else {
        (u128::from(ticks) * u128::from(numer)) / u128::from(denom)
    }
}

#[inline]
fn hist_bucket_index(val: u64) -> usize {
    if val < LOG_HIST_LINEAR as u64 {
        return usize::try_from(val).unwrap_or(0);
    }
    let exp = val.ilog2();
    if exp > LOG_HIST_MAX_EXP {
        return LOG_HIST_BUCKETS - 1;
    }
    let shift = exp - LOG_HIST_MIN_EXP;
    let sub = usize::try_from((val >> shift) & ((LOG_HIST_SUB_BUCKETS as u64) - 1)).unwrap_or(0);
    LOG_HIST_LINEAR + ((exp - LOG_HIST_MIN_EXP) as usize) * LOG_HIST_SUB_BUCKETS + sub
}

fn is_default_location_label(label: &str) -> bool {
    let mut parts = label.rsplitn(3, ':');
    let (Some(col), Some(line), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !file.is_empty()
        && !line.is_empty()
        && !col.is_empty()
        && line.bytes().all(|b| b.is_ascii_digit())
        && col.bytes().all(|b| b.is_ascii_digit())
}

enum SummaryStorage {
    Exact { small: Vec<u32>, large: Vec<u64> },
    LogHist(Box<[u32]>),
}

struct TaskSummaryAccum {
    count: u64,
    total_busy_ns: u128,
    min_ns: u64,
    max_ns: u64,
    long_counts: [u64; 3],
    storage: SummaryStorage,
}

impl TaskSummaryAccum {
    fn new() -> Self {
        Self {
            count: 0,
            total_busy_ns: 0,
            min_ns: u64::MAX,
            max_ns: 0,
            long_counts: [0; 3],
            storage: SummaryStorage::Exact {
                small: Vec::new(),
                large: Vec::new(),
            },
        }
    }

    fn merge(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.total_busy_ns = self.total_busy_ns.saturating_add(other.total_busy_ns);
        self.min_ns = self.min_ns.min(other.min_ns);
        self.max_ns = self.max_ns.max(other.max_ns);
        for (dst, src) in self.long_counts.iter_mut().zip(other.long_counts) {
            *dst = dst.saturating_add(src);
        }
        match (&mut self.storage, other.storage) {
            (
                SummaryStorage::Exact { small, large },
                SummaryStorage::Exact {
                    small: o_small,
                    large: o_large,
                },
            ) => {
                if small.len() + large.len() + o_small.len() + o_large.len()
                    <= EXACT_SPILL_THRESHOLD
                {
                    small.extend(o_small);
                    large.extend(o_large);
                } else {
                    let mut hist = vec![0_u32; LOG_HIST_BUCKETS].into_boxed_slice();
                    for &v in small.iter().chain(o_small.iter()) {
                        let idx = hist_bucket_index(u64::from(v));
                        hist[idx] = hist[idx].saturating_add(1);
                    }
                    for &v in large.iter().chain(o_large.iter()) {
                        let idx = hist_bucket_index(v);
                        hist[idx] = hist[idx].saturating_add(1);
                    }
                    self.storage = SummaryStorage::LogHist(hist);
                }
            }
            (SummaryStorage::LogHist(hist), SummaryStorage::LogHist(o_hist)) => {
                for (dst, src) in hist.iter_mut().zip(o_hist.iter()) {
                    *dst = dst.saturating_add(*src);
                }
            }
            (SummaryStorage::LogHist(hist), SummaryStorage::Exact { small, large }) => {
                for v in small {
                    let idx = hist_bucket_index(u64::from(v));
                    hist[idx] = hist[idx].saturating_add(1);
                }
                for v in large {
                    let idx = hist_bucket_index(v);
                    hist[idx] = hist[idx].saturating_add(1);
                }
            }
            (storage @ SummaryStorage::Exact { .. }, SummaryStorage::LogHist(mut hist)) => {
                if let SummaryStorage::Exact { small, large } = storage {
                    for &v in small.iter() {
                        let idx = hist_bucket_index(u64::from(v));
                        hist[idx] = hist[idx].saturating_add(1);
                    }
                    for &v in large.iter() {
                        let idx = hist_bucket_index(v);
                        hist[idx] = hist[idx].saturating_add(1);
                    }
                }
                *storage = SummaryStorage::LogHist(hist);
            }
        }
    }

    #[inline]
    fn record(&mut self, dur_ns: u64) {
        self.count += 1;
        self.total_busy_ns = self.total_busy_ns.saturating_add(u128::from(dur_ns));
        if dur_ns < self.min_ns {
            self.min_ns = dur_ns;
        }
        if dur_ns > self.max_ns {
            self.max_ns = dur_ns;
        }
        if dur_ns >= SUMMARY_LONG_THRESHOLDS_NS[0] {
            self.long_counts[0] += 1;
            if dur_ns >= SUMMARY_LONG_THRESHOLDS_NS[1] {
                self.long_counts[1] += 1;
                if dur_ns >= SUMMARY_LONG_THRESHOLDS_NS[2] {
                    self.long_counts[2] += 1;
                }
            }
        }
        match &mut self.storage {
            SummaryStorage::Exact { small, large } => {
                if usize::try_from(self.count).unwrap_or(usize::MAX) <= EXACT_SPILL_THRESHOLD {
                    if let Ok(d32) = u32::try_from(dur_ns) {
                        small.push(d32);
                    } else {
                        large.push(dur_ns);
                    }
                } else {
                    let mut hist = vec![0_u32; LOG_HIST_BUCKETS].into_boxed_slice();
                    for &v in small.iter() {
                        let idx = hist_bucket_index(u64::from(v));
                        hist[idx] = hist[idx].saturating_add(1);
                    }
                    for &v in large.iter() {
                        let idx = hist_bucket_index(v);
                        hist[idx] = hist[idx].saturating_add(1);
                    }
                    let idx = hist_bucket_index(dur_ns);
                    hist[idx] = hist[idx].saturating_add(1);
                    self.storage = SummaryStorage::LogHist(hist);
                }
            }
            SummaryStorage::LogHist(hist) => {
                let idx = hist_bucket_index(dur_ns);
                hist[idx] = hist[idx].saturating_add(1);
            }
        }
    }
}

#[derive(Default)]
struct InProcessSummary {
    spawn_events: u64,
    terminate_events: u64,
    workers: HashMap<u64, (u64, u128)>,
    tasks: HashMap<(u64, u32), TaskSummaryAccum>,
    default_label_by_task: HashMap<u64, u32>,
}

impl InProcessSummary {
    fn is_empty(&self) -> bool {
        self.spawn_events == 0
            && self.terminate_events == 0
            && self.workers.is_empty()
            && self.tasks.is_empty()
    }

    fn task_entry_mut(
        &mut self,
        task_id: u64,
        label_id: u32,
        is_default_label: bool,
    ) -> &mut TaskSummaryAccum {
        if task_id != 0 && is_default_label {
            self.default_label_by_task
                .entry(task_id)
                .or_insert(label_id);
        } else if task_id != 0
            && let Some(old_label_id) = self.default_label_by_task.remove(&task_id)
            && old_label_id != label_id
            && let Some(old_accum) = self.tasks.remove(&(task_id, old_label_id))
        {
            return match self.tasks.entry((task_id, label_id)) {
                Entry::Occupied(occupied) => {
                    let existing = occupied.into_mut();
                    existing.merge(old_accum);
                    existing
                }
                Entry::Vacant(vacant) => vacant.insert(old_accum),
            };
        }
        self.tasks
            .entry((task_id, label_id))
            .or_insert_with(TaskSummaryAccum::new)
    }

    fn record_poll(
        &mut self,
        tid: u64,
        task_id: u64,
        label_id: u32,
        is_default_label: bool,
        dur_ns: u64,
    ) {
        let worker = self.workers.entry(tid).or_default();
        worker.0 += 1;
        worker.1 = worker.1.saturating_add(u128::from(dur_ns));
        self.task_entry_mut(task_id, label_id, is_default_label)
            .record(dur_ns);
    }

    fn encode_and_clear(&mut self, out: &mut Vec<u8>) {
        out.clear();
        if self.is_empty() {
            return;
        }
        out.push(TAG_SUMMARY_SNAPSHOT);
        out.extend_from_slice(&0_u32.to_le_bytes()); // patched payload_len
        let body_start = out.len();

        out.extend_from_slice(&self.spawn_events.to_le_bytes());
        out.extend_from_slice(&self.terminate_events.to_le_bytes());
        let worker_count = u32::try_from(self.workers.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&worker_count.to_le_bytes());
        for (&tid, &(polls, busy_ns)) in self.workers.iter().take(worker_count as usize) {
            out.extend_from_slice(&tid.to_le_bytes());
            out.extend_from_slice(&polls.to_le_bytes());
            out.extend_from_slice(&busy_ns.to_le_bytes());
        }

        let task_count = u32::try_from(self.tasks.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&task_count.to_le_bytes());
        for (&(task_id, label_id), task) in self.tasks.iter().take(task_count as usize) {
            out.extend_from_slice(&task_id.to_le_bytes());
            out.extend_from_slice(&label_id.to_le_bytes());
            out.extend_from_slice(&task.count.to_le_bytes());
            out.extend_from_slice(&task.total_busy_ns.to_le_bytes());
            out.extend_from_slice(&task.min_ns.to_le_bytes());
            out.extend_from_slice(&task.max_ns.to_le_bytes());
            for &long_c in &task.long_counts {
                out.extend_from_slice(&long_c.to_le_bytes());
            }
            match &task.storage {
                SummaryStorage::Exact { small, large } => {
                    out.push(0);
                    let sc = u16::try_from(small.len()).unwrap_or(u16::MAX);
                    out.extend_from_slice(&sc.to_le_bytes());
                    for &v in small.iter().take(usize::from(sc)) {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    let lc = u16::try_from(large.len()).unwrap_or(u16::MAX);
                    out.extend_from_slice(&lc.to_le_bytes());
                    for &v in large.iter().take(usize::from(lc)) {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                }
                SummaryStorage::LogHist(hist) => {
                    out.push(1);
                    let nonzero = hist.iter().filter(|&&c| c > 0).count();
                    let nc = u16::try_from(nonzero).unwrap_or(u16::MAX);
                    out.extend_from_slice(&nc.to_le_bytes());
                    let mut written = 0_usize;
                    for (idx, &cnt) in hist.iter().enumerate() {
                        if cnt == 0 {
                            continue;
                        }
                        if written >= usize::from(nc) {
                            break;
                        }
                        out.extend_from_slice(
                            &u16::try_from(idx).unwrap_or(u16::MAX).to_le_bytes(),
                        );
                        out.extend_from_slice(&cnt.to_le_bytes());
                        written += 1;
                    }
                }
            }
        }

        let payload_len = u32::try_from(out.len() - body_start).unwrap_or(u32::MAX);
        out[1..5].copy_from_slice(&payload_len.to_le_bytes());

        self.spawn_events = 0;
        self.terminate_events = 0;
        self.workers.clear();
        self.tasks.clear();
        self.default_label_by_task.clear();
    }
}

struct BinaryRegistry {
    labels: HashMap<Box<str>, u32>,
    rayon_labels: HashMap<Box<str>, u32>,
    label_is_default: Vec<bool>,
    next_label_id: u32,
    tids: HashMap<u64, u16>,
    next_tid_idx: u16,
}

impl BinaryRegistry {
    fn new() -> Self {
        Self {
            labels: HashMap::new(),
            rayon_labels: HashMap::new(),
            label_is_default: Vec::new(),
            next_label_id: 0,
            tids: HashMap::new(),
            next_tid_idx: 0,
        }
    }
}

/// Lock-free single-producer / Mutex-drained 16 KiB per-thread poll ring.
///
/// Producer writes two relaxed `AtomicU64` words per poll and advances `tail` with `Release`.
/// Consumer acquires `drain_lock` (only when full, on `flush()`, or on thread exit), loads `tail`
/// with `Acquire`, drains entries into a single `TAG_POLL_CHUNK_16` write or into `summary`, and
/// advances `head` with `Release`. Zero `unsafe`, zero per-poll mutex locking.
struct ThreadRing {
    tid: u64,
    tid_idx: AtomicU16,
    tid_def_written: AtomicBool,
    slots: Box<[[AtomicU64; 2]]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    drain_buf: Mutex<Vec<u8>>,
}

impl ThreadRing {
    fn new(tid: u64, tid_idx: u16, tid_def_written: bool) -> Self {
        let slots: Vec<[AtomicU64; 2]> = (0..RING_CAP)
            .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
            .collect();
        Self {
            tid,
            tid_idx: AtomicU16::new(tid_idx),
            tid_def_written: AtomicBool::new(tid_def_written),
            slots: slots.into_boxed_slice(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            drain_buf: Mutex::new(Vec::new()),
        }
    }

    fn drain_into(&self, sink: &SharedSink) -> io::Result<()> {
        let mut scratch = self
            .drain_buf
            .lock()
            .map_err(|_| io::Error::other("task stitch ring drain lock poisoned"))?;
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let count = tail.wrapping_sub(head);
        if count == 0 {
            return Ok(());
        }
        if sink.summary_only.load(Ordering::Acquire) {
            self.drain_into_summary(sink, head, count)?;
            self.head.store(tail, Ordering::Release);
            return Ok(());
        }
        self.drain_into_chunks(sink, &mut scratch, head, tail, count)
    }

    fn drain_into_summary(&self, sink: &SharedSink, head: usize, count: usize) -> io::Result<()> {
        let mut summary = sink
            .summary
            .lock()
            .map_err(|_| io::Error::other("task stitch summary lock poisoned"))?;
        let mut total_busy = 0_u128;
        let mut last_key = (u64::MAX, u32::MAX);
        let mut cached_is_default: Option<(u32, bool)> = None;
        let mut label_lookup = |label_id: u32| -> bool {
            if let Some((cid, flag)) = cached_is_default
                && cid == label_id
            {
                return flag;
            }
            let flag = sink
                .registry
                .lock()
                .ok()
                .and_then(|reg| reg.label_is_default.get(label_id as usize).copied())
                .unwrap_or(false);
            cached_is_default = Some((label_id, flag));
            flag
        };
        let mut task_ref: Option<&mut TaskSummaryAccum> = None;
        for i in 0..count {
            let slot = &self.slots[head.wrapping_add(i) & RING_MASK];
            let w0 = slot[0].load(Ordering::Relaxed);
            let w1 = slot[1].load(Ordering::Relaxed);
            let label_id = (w0 >> 48) as u32;
            let dur_ticks = u32::try_from(w1 & 0xffff_ffff).unwrap_or(u32::MAX);
            let task_id = u64::from((w1 >> 32) as u32);
            let dur_ns = ticks_to_ns_u64(u64::from(dur_ticks), sink.tick_numer, sink.tick_denom);
            total_busy = total_busy.saturating_add(u128::from(dur_ns));
            if (task_id, label_id) != last_key {
                let is_default = label_lookup(label_id);
                last_key = (task_id, label_id);
                task_ref = Some(summary.task_entry_mut(task_id, label_id, is_default));
            }
            if let Some(task) = &mut task_ref {
                task.record(dur_ns);
            }
        }
        let worker = summary.workers.entry(self.tid).or_default();
        worker.0 += count as u64;
        worker.1 = worker.1.saturating_add(total_busy);
        Ok(())
    }

    fn write_wide_polls(
        &self,
        sink: &SharedSink,
        head: usize,
        tail: usize,
        count: usize,
    ) -> io::Result<()> {
        let mut buf = Vec::with_capacity(count * 45);
        for i in 0..count {
            let slot = &self.slots[head.wrapping_add(i) & RING_MASK];
            let w0 = slot[0].load(Ordering::Relaxed);
            let w1 = slot[1].load(Ordering::Relaxed);
            let start_ticks = w0 & MAX_RING_START_TICKS;
            let label_id = (w0 >> 48) as u32;
            let dur_ticks = u32::try_from(w1 & 0xffff_ffff).unwrap_or(u32::MAX);
            let task_id = u64::from((w1 >> 32) as u32);
            let start_ns = sink.base_unix_ns.saturating_add(ticks_to_ns_u128(
                start_ticks,
                sink.tick_numer,
                sink.tick_denom,
            ));
            let dur_ns = ticks_to_ns_u64(u64::from(dur_ticks), sink.tick_numer, sink.tick_denom);
            let mut rec = [0_u8; 45];
            rec[0] = TAG_POLL_WIDE;
            rec[1..5].copy_from_slice(&label_id.to_le_bytes());
            rec[5..13].copy_from_slice(&self.tid.to_le_bytes());
            rec[13..21].copy_from_slice(&task_id.to_le_bytes());
            rec[21..37].copy_from_slice(&start_ns.to_le_bytes());
            rec[37..45].copy_from_slice(&dur_ns.to_le_bytes());
            buf.extend_from_slice(&rec);
        }
        let res = {
            let mut writer = sink
                .writer
                .lock()
                .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
            writer.write_all(&buf)
        };
        self.head.store(tail, Ordering::Release);
        if let Err(err) = res {
            sink.write_failed.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }

    fn drain_into_chunks(
        &self,
        sink: &SharedSink,
        scratch: &mut Vec<u8>,
        head: usize,
        tail: usize,
        count: usize,
    ) -> io::Result<()> {
        let tid_idx = if self.tid_def_written.load(Ordering::Acquire) {
            self.tid_idx.load(Ordering::Relaxed)
        } else {
            let idx = sink.register_tid(self.tid);
            if idx == u16::MAX {
                if sink.write_failed.load(Ordering::Acquire) {
                    self.head.store(tail, Ordering::Release);
                    return Err(io::Error::other("task stitch background write failed"));
                }
                return self.write_wide_polls(sink, head, tail, count);
            }
            self.tid_idx.store(idx, Ordering::Release);
            self.tid_def_written.store(true, Ordering::Release);
            idx
        };

        scratch.clear();
        let needed = 16 + count * 16;
        if scratch.capacity() < needed {
            scratch.reserve(needed);
        }

        let mut i = 0;
        while i < count {
            let first = &self.slots[head.wrapping_add(i) & RING_MASK];
            let first_w0 = first[0].load(Ordering::Relaxed);
            let chunk_base_ticks = first_w0 & MAX_RING_START_TICKS;

            let hdr_pos = scratch.len();
            scratch.extend_from_slice(&[0_u8; 16]);
            let mut chunk_count = 0_u32;

            while i < count {
                let slot = &self.slots[head.wrapping_add(i) & RING_MASK];
                let w0 = slot[0].load(Ordering::Relaxed);
                let w1 = slot[1].load(Ordering::Relaxed);
                let start_ticks = w0 & MAX_RING_START_TICKS;
                let rel = start_ticks.saturating_sub(chunk_base_ticks);
                if chunk_count > 0
                    && (start_ticks < chunk_base_ticks || u32::try_from(rel).is_err())
                {
                    break;
                }
                let rel_u32 = u32::try_from(rel).unwrap_or(0);
                let label_id = (w0 >> 48) as u32;
                let dur_ticks = u32::try_from(w1 & 0xffff_ffff).unwrap_or(u32::MAX);
                let task_id = (w1 >> 32) as u32;
                let mut rec = [0_u8; 16];
                rec[0..4].copy_from_slice(&rel_u32.to_le_bytes());
                rec[4..8].copy_from_slice(&dur_ticks.to_le_bytes());
                rec[8..12].copy_from_slice(&task_id.to_le_bytes());
                rec[12..16].copy_from_slice(&label_id.to_le_bytes());
                scratch.extend_from_slice(&rec);
                chunk_count += 1;
                i += 1;
            }

            scratch[hdr_pos] = TAG_POLL_CHUNK_16;
            scratch[hdr_pos + 1] = 0;
            scratch[hdr_pos + 2..hdr_pos + 4].copy_from_slice(&tid_idx.to_le_bytes());
            scratch[hdr_pos + 4..hdr_pos + 8].copy_from_slice(&chunk_count.to_le_bytes());
            scratch[hdr_pos + 8..hdr_pos + 16].copy_from_slice(&chunk_base_ticks.to_le_bytes());
        }

        let res = {
            let mut writer = sink
                .writer
                .lock()
                .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
            writer.write_all(scratch)
        };
        self.head.store(tail, Ordering::Release);
        if let Err(err) = res {
            sink.write_failed.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }
}

struct SharedSink {
    id: u64,
    base_unix_ns: u128,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    base_ticks: u64,
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    base_instant: Instant,
    tick_numer: u32,
    tick_denom: u32,
    summary_only: AtomicBool,
    write_failed: AtomicBool,
    provenance_flags: AtomicU8,
    registry: Mutex<BinaryRegistry>,
    summary: Mutex<InProcessSummary>,
    writer: Arc<Mutex<BufWriter<File>>>,
    rings: Mutex<Vec<Weak<ThreadRing>>>,
}

impl SharedSink {
    fn new(mut file: File) -> io::Result<Self> {
        let (tick_numer, tick_denom) = monotonic_timebase();
        let base_unix_ns = unix_ns_now();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let base_ticks = raw_monotonic_ticks();
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let base_instant = Instant::now();
        let provenance_flags = AtomicU8::new(0);

        let mut header = [0_u8; HSTL_HEADER_LEN];
        header[0..4].copy_from_slice(HSTL_MAGIC);
        header[4] = HSTL_VERSION;
        header[5] = provenance_flags.load(Ordering::Relaxed);
        header[8..24].copy_from_slice(&base_unix_ns.to_le_bytes());
        header[24..28].copy_from_slice(&tick_numer.to_le_bytes());
        header[28..32].copy_from_slice(&tick_denom.to_le_bytes());
        file.write_all(&header)?;

        Ok(Self {
            id: NEXT_SINK_ID.fetch_add(1, Ordering::Relaxed),
            base_unix_ns,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            base_ticks,
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            base_instant,
            tick_numer,
            tick_denom,
            summary_only: AtomicBool::new(false),
            write_failed: AtomicBool::new(false),
            provenance_flags,
            registry: Mutex::new(BinaryRegistry::new()),
            summary: Mutex::new(InProcessSummary::default()),
            writer: Arc::new(Mutex::new(BufWriter::with_capacity(64 * 1024, file))),
            rings: Mutex::new(Vec::new()),
        })
    }

    #[inline]
    fn elapsed_ticks(&self, raw_ticks: u64) -> u64 {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            raw_ticks.saturating_sub(self.base_ticks)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = self;
            raw_ticks
        }
    }

    #[inline]
    fn now_ticks_raw(&self) -> u64 {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let _ = self;
            raw_monotonic_ticks()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            raw_monotonic_ticks_from(self.base_instant)
        }
    }

    #[cfg(any(
        feature = "rayon-jobs",
        all(
            any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
            tokio_unstable
        )
    ))]
    #[inline]
    fn now_unix_ns(&self) -> u128 {
        let elapsed = self.elapsed_ticks(self.now_ticks_raw());
        self.base_unix_ns.saturating_add(ticks_to_ns_u128(
            elapsed,
            self.tick_numer,
            self.tick_denom,
        ))
    }
}

#[cfg(any(
    feature = "rayon-jobs",
    all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    )
))]
impl SharedSink {
    fn write_spawn(&self, id: u64, label: impl FnOnce() -> Option<u32>) {
        if self.summary_only.load(Ordering::Acquire) {
            if let Ok(mut summary) = self.summary.lock() {
                summary.spawn_events += 1;
            }
            return;
        }
        let timestamp = self.now_unix_ns();
        let Some(label_id) = label() else { return };
        let mut rec = [0_u8; 37];
        rec[0] = TAG_SPAWN;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&current_os_tid().to_le_bytes());
        rec[13..21].copy_from_slice(&id.to_le_bytes());
        rec[21..37].copy_from_slice(&timestamp.to_le_bytes());
        self.write_record_atomic(&rec);
    }

    fn write_terminate(&self, id: u64) {
        if self.summary_only.load(Ordering::Acquire) {
            if let Ok(mut summary) = self.summary.lock() {
                summary.terminate_events += 1;
            }
            return;
        }
        let mut rec = [0_u8; 33];
        rec[0] = TAG_TERMINATE;
        rec[1..9].copy_from_slice(&current_os_tid().to_le_bytes());
        rec[9..17].copy_from_slice(&id.to_le_bytes());
        rec[17..33].copy_from_slice(&self.now_unix_ns().to_le_bytes());
        self.write_record_atomic(&rec);
    }
}

impl SharedSink {
    /// Interns `label` into the binary stream, writing `TAG_LABEL_DEF` directly to `self.writer`
    /// while holding `self.registry` so no thread can flush a record referencing `label_id`
    /// before its definition appears in the file.
    fn intern_label(&self, label: &str) -> Option<u32> {
        self.intern_typed_label(label, TAG_LABEL_DEF)
    }

    fn intern_typed_label(&self, label: &str, tag: u8) -> Option<u32> {
        let clamped = clamp_utf8_len(label, usize::from(u16::MAX));
        let mut reg = self.registry.lock().ok()?;
        let labels = if tag == TAG_RAYON_LABEL_DEF {
            &reg.rayon_labels
        } else {
            &reg.labels
        };
        if let Some(&id) = labels.get(clamped) {
            return Some(id);
        }
        if reg.next_label_id == u32::MAX {
            return None;
        }
        let id = reg.next_label_id;
        let len_u16 = u16::try_from(clamped.len()).ok()?;
        let mut hdr = [0_u8; 7];
        hdr[0] = tag;
        hdr[1..5].copy_from_slice(&id.to_le_bytes());
        hdr[5..7].copy_from_slice(&len_u16.to_le_bytes());
        {
            let mut writer = self.writer.lock().ok()?;
            if writer.write_all(&hdr).is_err() || writer.write_all(clamped.as_bytes()).is_err() {
                self.write_failed.store(true, Ordering::Release);
                return None;
            }
        }
        reg.next_label_id += 1;
        reg.label_is_default
            .push(is_default_location_label(clamped));
        let labels = if tag == TAG_RAYON_LABEL_DEF {
            &mut reg.rayon_labels
        } else {
            &mut reg.labels
        };
        labels.insert(Box::from(clamped), id);
        Some(id)
    }

    fn register_tid(&self, tid: u64) -> u16 {
        let Ok(mut reg) = self.registry.lock() else {
            return u16::MAX;
        };
        if let Some(&idx) = reg.tids.get(&tid) {
            return idx;
        }
        if reg.next_tid_idx == u16::MAX {
            return u16::MAX;
        }
        let idx = reg.next_tid_idx;
        let mut rec = [0_u8; 11];
        rec[0] = TAG_TID_DEF;
        rec[1..3].copy_from_slice(&idx.to_le_bytes());
        rec[3..11].copy_from_slice(&tid.to_le_bytes());
        {
            let Ok(mut writer) = self.writer.lock() else {
                return u16::MAX;
            };
            if writer.write_all(&rec).is_err() {
                self.write_failed.store(true, Ordering::Release);
                return u16::MAX;
            }
        }
        reg.next_tid_idx += 1;
        reg.tids.insert(tid, idx);
        idx
    }

    fn register_ring(&self, ring: &Arc<ThreadRing>) {
        if let Ok(mut list) = self.rings.lock() {
            list.retain(|weak| weak.strong_count() > 0);
            list.push(Arc::downgrade(ring));
        }
    }

    fn write_record_atomic(&self, bytes: &[u8]) {
        match self.writer.lock() {
            Ok(mut writer) => {
                if writer.write_all(bytes).is_err() {
                    self.write_failed.store(true, Ordering::Release);
                }
            }
            Err(_) => {
                self.write_failed.store(true, Ordering::Release);
            }
        }
    }

    fn flush_all(&self) -> io::Result<()> {
        let live_rings: Vec<Arc<ThreadRing>> = {
            let mut list = self
                .rings
                .lock()
                .map_err(|_| io::Error::other("task stitch ring registry lock poisoned"))?;
            let mut live = Vec::with_capacity(list.len());
            list.retain(|weak| {
                if let Some(arc) = weak.upgrade() {
                    live.push(arc);
                    true
                } else {
                    false
                }
            });
            live
        };

        for ring in live_rings {
            ring.drain_into(self)?;
        }

        if self.summary_only.load(Ordering::Acquire) {
            let mut snapshot = Vec::new();
            {
                let mut summary = self
                    .summary
                    .lock()
                    .map_err(|_| io::Error::other("task stitch summary lock poisoned"))?;
                summary.encode_and_clear(&mut snapshot);
            }
            if !snapshot.is_empty() {
                let mut writer = self
                    .writer
                    .lock()
                    .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
                if let Err(err) = writer.write_all(&snapshot) {
                    self.write_failed.store(true, Ordering::Release);
                    return Err(err);
                }
            }
        }

        let mut writer = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
        let flags = self.provenance_flags.load(Ordering::Acquire);
        if flags != 0 {
            match writer.seek(SeekFrom::Start(5)) {
                Ok(_) => {
                    if let Err(err) = writer.write_all(&[flags]) {
                        self.write_failed.store(true, Ordering::Release);
                        return Err(err);
                    }
                    if let Err(err) = writer.seek(SeekFrom::End(0))
                        && err.kind() != io::ErrorKind::NotSeekable
                    {
                        self.write_failed.store(true, Ordering::Release);
                        return Err(err);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotSeekable => {}
                Err(err) => {
                    self.write_failed.store(true, Ordering::Release);
                    return Err(err);
                }
            }
        }
        writer.flush()?;
        if self.write_failed.load(Ordering::Acquire) {
            return Err(io::Error::other("task stitch background write failed"));
        }
        Ok(())
    }
}

struct LabelTable {
    shards: [Mutex<HashMap<u64, Option<u32>>>; LABEL_SHARDS],
    custom_label_count: AtomicUsize,
    label_version: AtomicU64,
}

impl LabelTable {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
            custom_label_count: AtomicUsize::new(0),
            label_version: AtomicU64::new(0),
        }
    }

    #[inline]
    fn shard_for(&self, task_id: u64) -> &Mutex<HashMap<u64, Option<u32>>> {
        let idx =
            usize::try_from((task_id ^ (task_id >> 4)) & ((LABEL_SHARDS as u64) - 1)).unwrap_or(0);
        &self.shards[idx]
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    fn on_spawn(&self, task_id: u64) {
        if let Ok(mut guard) = self.shard_for(task_id).lock() {
            guard.entry(task_id).or_insert(None);
        }
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    fn on_terminate(&self, task_id: u64) {
        if task_id == 0 {
            return;
        }
        if let Ok(mut guard) = self.shard_for(task_id).lock()
            && let Some(Some(_)) = guard.remove(&task_id)
        {
            self.custom_label_count.fetch_sub(1, Ordering::Release);
        }
    }

    fn contains_task(&self, task_id: u64) -> bool {
        self.shard_for(task_id)
            .lock()
            .is_ok_and(|guard| guard.contains_key(&task_id))
    }

    fn set_label_id(&self, task_id: u64, label_id: u32) {
        if let Ok(mut guard) = self.shard_for(task_id).lock()
            && let Some(slot) = guard.get_mut(&task_id)
        {
            if slot.replace(label_id).is_none() {
                self.custom_label_count.fetch_add(1, Ordering::Release);
            }
            self.label_version.fetch_add(1, Ordering::Release);
        }
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    fn get_custom_label(&self, task_id: u64) -> Option<u32> {
        self.shard_for(task_id)
            .lock()
            .ok()
            .and_then(|guard| guard.get(&task_id).copied().flatten())
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable,
        test
    ))]
    fn is_empty(&self) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.lock().is_ok_and(|g| g.is_empty()))
    }
}

/// Shared handle into a recorder's [`SharedSink`] used by sibling tracing layers.
///
/// Cloning is cheap and dropping does **not** flush the sink; only [`TaskStitchRecorder`] (or the
/// owning guard) flushes on drop or explicit [`TaskStitchRecorder::flush`].
#[cfg(feature = "tracing")]
#[derive(Clone)]
pub(crate) struct SpanSink {
    sink: Arc<SharedSink>,
    alive: Arc<()>,
}

#[cfg(feature = "tracing")]
impl SpanSink {
    #[inline]
    pub(crate) fn now_raw_ticks(&self) -> u64 {
        self.sink.now_ticks_raw()
    }

    pub(crate) fn record_raw_interval(
        &self,
        label: &str,
        start_raw: u64,
        end_raw: u64,
        task_id: u64,
    ) {
        let Some(label_id) = self.sink.intern_label(label) else {
            return;
        };
        let start_ticks = self.sink.elapsed_ticks(start_raw);
        let dur_ticks = end_raw.saturating_sub(start_raw);
        TLS_HOT.with(|tls| {
            let state = &mut *tls.state.borrow_mut();
            let ring_idx = state.ring_idx_for(&self.sink, &self.alive);
            let rh = &mut state.rings[ring_idx];
            record_poll_to_ring(rh, &self.sink, start_ticks, dur_ticks, task_id, label_id);
        });
    }
}

/// Future wrapper returned by [`TaskStitchRecorder::instrument`].
///
/// Records every poll interval `(os_tid, start_ticks, dur_ticks, task_id, label_id)` directly into
/// the calling thread's lock-free `HSTL` v2 ring (or zero-disk summary aggregator). Works on
/// `block_on` root futures, spawned tasks, and arbitrarily nested instrumented futures on stable
/// Rust without `--cfg tokio_unstable`.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct InstrumentedFuture<F> {
    sink: Arc<SharedSink>,
    alive: Arc<()>,
    label_id: Option<u32>,
    future: F,
}

impl<F: Future> Future for InstrumentedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `self` is pinned and `future` is never moved out; `InstrumentedFuture` does not
        // implement `Drop`.
        let this = unsafe { self.get_unchecked_mut() };
        let label_id = this.label_id;
        let start_raw = label_id.map(|_| this.sink.now_ticks_raw());
        // SAFETY: `this.future` is structurally pinned to `self`.
        let inner = unsafe { Pin::new_unchecked(&mut this.future) };
        let result = inner.poll(cx);
        if let (Some(label_id), Some(start_raw)) = (label_id, start_raw) {
            let end_raw = this.sink.now_ticks_raw();
            let start_ticks = this.sink.elapsed_ticks(start_raw);
            let dur_ticks = end_raw.saturating_sub(start_raw);
            let task_id = current_task_id();
            TLS_HOT.with(|tls| {
                let state = &mut *tls.state.borrow_mut();
                let ring_idx = state.ring_idx_for(&this.sink, &this.alive);
                let rh = &mut state.rings[ring_idx];
                record_poll_to_ring(rh, &this.sink, start_ticks, dur_ticks, task_id, label_id);
            });
        }
        result
    }
}

#[derive(Clone)]
pub struct TaskStitchRecorder {
    sink: Arc<SharedSink>,
    alive: Arc<()>,
    labels: Arc<LabelTable>,
    path: PathBuf,
    lifecycle_events: bool,
}

struct ThreadRingHandle {
    sink_id: u64,
    sink: Arc<SharedSink>,
    sink_alive: Weak<()>,
    ring: Arc<ThreadRing>,
    local_tail: usize,
    cached_head: usize,
}

impl Drop for ThreadRingHandle {
    fn drop(&mut self) {
        let _ = self.ring.drain_into(&self.sink);
    }
}

#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
#[derive(Clone, Copy)]
struct LabelCacheSlot {
    sink_id: u64,
    version: u64,
    task_id: u64,
    label_id: Option<u32>,
}

#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
impl LabelCacheSlot {
    const fn empty() -> Self {
        Self {
            sink_id: 0,
            version: 0,
            task_id: 0,
            label_id: None,
        }
    }
}

#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
#[derive(Clone, Copy)]
struct LocCacheSlot {
    sink_id: u64,
    loc_ptr: usize,
    label_id: u32,
}

#[cfg(all(
    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
    tokio_unstable
))]
impl LocCacheSlot {
    const fn empty() -> Self {
        Self {
            sink_id: 0,
            loc_ptr: 0,
            label_id: 0,
        }
    }
}

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
#[derive(Clone, Copy)]
struct TaskIdCacheSlot {
    id: Option<tokio::task::Id>,
    value: u64,
}

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
impl TaskIdCacheSlot {
    const fn empty() -> Self {
        Self { id: None, value: 0 }
    }
}

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
struct QuickHasher(u64);

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
impl std::hash::Hasher for QuickHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i;
    }
}

struct ThreadLocalState {
    rings: Vec<ThreadRingHandle>,
    last_sink_id: u64,
    last_ring_idx: usize,
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    label_cache: [LabelCacheSlot; TLS_LABEL_CACHE_SLOTS],
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    loc_cache: [LocCacheSlot; TLS_LOC_CACHE_SLOTS],
    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    task_id_cache: [TaskIdCacheSlot; TLS_TASK_ID_CACHE_SLOTS],
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    loc_scratch: String,
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    poll_overflow: Vec<u64>,
}

impl ThreadLocalState {
    const fn new() -> Self {
        Self {
            rings: Vec::new(),
            last_sink_id: 0,
            last_ring_idx: 0,
            #[cfg(all(
                any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                tokio_unstable
            ))]
            label_cache: [LabelCacheSlot::empty(); TLS_LABEL_CACHE_SLOTS],
            #[cfg(all(
                any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                tokio_unstable
            ))]
            loc_cache: [LocCacheSlot::empty(); TLS_LOC_CACHE_SLOTS],
            #[cfg(any(
                feature = "runtime-metrics",
                feature = "runtime-hooks",
                feature = "runtime-hooks-if-unstable"
            ))]
            task_id_cache: [TaskIdCacheSlot::empty(); TLS_TASK_ID_CACHE_SLOTS],
            #[cfg(all(
                any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                tokio_unstable
            ))]
            loc_scratch: String::new(),
            #[cfg(all(
                any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                tokio_unstable
            ))]
            poll_overflow: Vec::new(),
        }
    }

    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    #[inline]
    fn resolve_task_id(&mut self, id: tokio::task::Id) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = QuickHasher(0);
        id.hash(&mut h);
        let slot_idx =
            usize::try_from(h.finish() & ((TLS_TASK_ID_CACHE_SLOTS as u64) - 1)).unwrap_or(0);
        let slot = &mut self.task_id_cache[slot_idx];
        if slot.id == Some(id) {
            return slot.value;
        }
        let value = task_id_u64(id);
        slot.id = Some(id);
        slot.value = value;
        value
    }

    #[inline]
    fn ring_idx_for(&mut self, sink: &Arc<SharedSink>, sink_alive: &Arc<()>) -> usize {
        if self.last_sink_id == sink.id && self.last_ring_idx < self.rings.len() {
            return self.last_ring_idx;
        }
        self.ring_idx_for_cold(sink, sink_alive)
    }

    #[cold]
    fn ring_idx_for_cold(&mut self, sink: &Arc<SharedSink>, sink_alive: &Arc<()>) -> usize {
        // Reclaim rings whose owning recorders, span sinks, futures, and hooks have all dropped.
        self.rings.retain(|rh| rh.sink_alive.strong_count() > 0);
        if let Some(idx) = self.rings.iter().position(|rh| rh.sink_id == sink.id) {
            self.last_sink_id = sink.id;
            self.last_ring_idx = idx;
            return idx;
        }
        let tid = current_os_tid();
        let (tid_idx, tid_def_written) = if sink.summary_only.load(Ordering::Acquire) {
            (u16::MAX, false)
        } else {
            let idx = sink.register_tid(tid);
            (idx, idx != u16::MAX)
        };
        let ring = Arc::new(ThreadRing::new(tid, tid_idx, tid_def_written));
        sink.register_ring(&ring);
        self.rings.push(ThreadRingHandle {
            sink_id: sink.id,
            sink: Arc::clone(sink),
            sink_alive: Arc::downgrade(sink_alive),
            ring,
            local_tail: 0,
            cached_head: 0,
        });
        let idx = self.rings.len() - 1;
        self.last_sink_id = sink.id;
        self.last_ring_idx = idx;
        idx
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[inline]
    fn lookup_custom_label(
        &mut self,
        sink_id: u64,
        labels: &LabelTable,
        task_id: u64,
    ) -> Option<u32> {
        let version = labels.label_version.load(Ordering::Acquire);
        let slot_idx = usize::try_from(task_id & ((TLS_LABEL_CACHE_SLOTS as u64) - 1)).unwrap_or(0);
        let slot = &mut self.label_cache[slot_idx];
        if slot.sink_id != sink_id || slot.task_id != task_id || slot.version != version {
            slot.sink_id = sink_id;
            slot.version = version;
            slot.task_id = task_id;
            slot.label_id = labels.get_custom_label(task_id);
        }
        slot.label_id
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[inline]
    fn resolve_location_label(
        &mut self,
        sink: &SharedSink,
        loc: &'static std::panic::Location<'static>,
    ) -> Option<u32> {
        let loc_ptr = std::ptr::from_ref(loc) as usize;
        let slot_idx = ((loc_ptr >> 4) ^ (loc_ptr >> 10)) & (TLS_LOC_CACHE_SLOTS - 1);
        let slot = &mut self.loc_cache[slot_idx];
        if slot.sink_id == sink.id && slot.loc_ptr == loc_ptr {
            return Some(slot.label_id);
        }
        self.resolve_location_label_cold(sink, loc, loc_ptr, slot_idx)
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[cold]
    fn resolve_location_label_cold(
        &mut self,
        sink: &SharedSink,
        loc: &'static std::panic::Location<'static>,
        loc_ptr: usize,
        slot_idx: usize,
    ) -> Option<u32> {
        use std::fmt::Write as _;
        self.loc_scratch.clear();
        let _ = write!(
            self.loc_scratch,
            "{}:{}:{}",
            loc.file(),
            loc.line(),
            loc.column()
        );
        let label_id = sink.intern_label(&self.loc_scratch)?;
        let slot = &mut self.loc_cache[slot_idx];
        slot.sink_id = sink.id;
        slot.loc_ptr = loc_ptr;
        slot.label_id = label_id;
        Some(label_id)
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    fn evict_label(&mut self, sink_id: u64, task_id: u64) {
        let slot_idx = usize::try_from(task_id & ((TLS_LABEL_CACHE_SLOTS as u64) - 1)).unwrap_or(0);
        let slot = &mut self.label_cache[slot_idx];
        if slot.sink_id == sink_id && slot.task_id == task_id {
            slot.task_id = 0;
            slot.label_id = None;
        }
    }
}

/// Single unified thread-local slot combining the zero-alloc active-poll stack and ring caches.
struct TlsHot {
    os_tid: Cell<u64>,
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    poll_top: Cell<u64>,
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    poll_depth: Cell<u32>,
    state: RefCell<ThreadLocalState>,
}

impl TlsHot {
    const fn new() -> Self {
        Self {
            os_tid: Cell::new(u64::MAX),
            #[cfg(all(
                any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                tokio_unstable
            ))]
            poll_top: Cell::new(0),
            #[cfg(all(
                any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                tokio_unstable
            ))]
            poll_depth: Cell::new(0),
            state: RefCell::new(ThreadLocalState::new()),
        }
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[inline]
    fn push_poll(&self, start_raw: u64) {
        let depth = self.poll_depth.get();
        if depth == 0 {
            self.poll_top.set(start_raw);
            self.poll_depth.set(1);
        } else {
            self.state.borrow_mut().poll_overflow.push(start_raw);
            self.poll_depth.set(depth + 1);
        }
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[inline]
    fn pop_poll(&self) -> Option<u64> {
        let depth = self.poll_depth.get();
        if depth == 0 {
            return None;
        }
        if depth == 1 {
            self.poll_depth.set(0);
            Some(self.poll_top.get())
        } else {
            self.poll_depth.set(depth - 1);
            self.state.borrow_mut().poll_overflow.pop()
        }
    }
}

thread_local! {
    static TLS_HOT: TlsHot = const { TlsHot::new() };
}

#[inline]
fn unix_ns_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn clamp_utf8_len(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn current_os_tid_uncached() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let mut tid = 0_u64;
        // SAFETY: pthread_threadid_np(0, &raw mut tid) queries the calling thread's Mach thread ID.
        unsafe {
            libc::pthread_threadid_np(0, &raw mut tid);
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

#[inline]
fn current_os_tid() -> u64 {
    TLS_HOT.with(|tls| {
        let cached = tls.os_tid.get();
        if cached == u64::MAX {
            let tid = current_os_tid_uncached();
            tls.os_tid.set(tid);
            tid
        } else {
            cached
        }
    })
}

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
struct TaskIdParser {
    value: u64,
    valid: bool,
    seen_digit: bool,
}

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
impl std::fmt::Write for TaskIdParser {
    #[inline]
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        for &b in s.as_bytes() {
            if !b.is_ascii_digit() {
                self.valid = false;
                return Err(std::fmt::Error);
            }
            let Some(next) = self
                .value
                .checked_mul(10)
                .and_then(|v| v.checked_add(u64::from(b - b'0')))
            else {
                self.valid = false;
                return Err(std::fmt::Error);
            };
            self.value = next;
            self.seen_digit = true;
        }
        Ok(())
    }
}

#[cfg(any(
    feature = "runtime-metrics",
    feature = "runtime-hooks",
    feature = "runtime-hooks-if-unstable"
))]
#[inline]
fn task_id_u64(id: tokio::task::Id) -> u64 {
    use std::fmt::Write as _;
    let mut parser = TaskIdParser {
        value: 0,
        valid: true,
        seen_digit: false,
    };
    if write!(parser, "{id}").is_ok() && parser.valid && parser.seen_digit {
        parser.value
    } else {
        0
    }
}

#[inline]
pub(crate) fn current_task_id() -> u64 {
    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    {
        tokio::task::try_id().map_or(0, |id| {
            TLS_HOT.with(|tls| tls.state.borrow_mut().resolve_task_id(id))
        })
    }
    #[cfg(not(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    )))]
    {
        0
    }
}

#[cold]
fn emit_wide_poll(
    rh: &ThreadRingHandle,
    sink: &SharedSink,
    start_ticks: u64,
    dur_ticks: u64,
    task_id: u64,
    label_id: u32,
) {
    let dur_ns = ticks_to_ns_u64(dur_ticks, sink.tick_numer, sink.tick_denom);
    if sink.summary_only.load(Ordering::Acquire) {
        let is_default = sink
            .registry
            .lock()
            .ok()
            .and_then(|reg| reg.label_is_default.get(label_id as usize).copied())
            .unwrap_or(false);
        if let Ok(mut summary) = sink.summary.lock() {
            summary.record_poll(rh.ring.tid, task_id, label_id, is_default, dur_ns);
        }
        return;
    }
    let start_ns = sink.base_unix_ns.saturating_add(ticks_to_ns_u128(
        start_ticks,
        sink.tick_numer,
        sink.tick_denom,
    ));
    let mut rec = [0_u8; 45];
    rec[0] = TAG_POLL_WIDE;
    rec[1..5].copy_from_slice(&label_id.to_le_bytes());
    rec[5..13].copy_from_slice(&rh.ring.tid.to_le_bytes());
    rec[13..21].copy_from_slice(&task_id.to_le_bytes());
    rec[21..37].copy_from_slice(&start_ns.to_le_bytes());
    rec[37..45].copy_from_slice(&dur_ns.to_le_bytes());
    sink.write_record_atomic(&rec);
}

#[inline]
fn record_poll_to_ring(
    rh: &mut ThreadRingHandle,
    sink: &SharedSink,
    start_ticks: u64,
    dur_ticks: u64,
    task_id: u64,
    label_id: u32,
) {
    if start_ticks <= MAX_RING_START_TICKS
        && dur_ticks < u64::from(u32::MAX)
        && u16::try_from(label_id).is_ok()
        && let Ok(task_id_u32) = u32::try_from(task_id)
    {
        let t = rh.local_tail;
        if t.wrapping_sub(rh.cached_head) >= RING_CAP {
            rh.cached_head = rh.ring.head.load(Ordering::Acquire);
            if t.wrapping_sub(rh.cached_head) >= RING_CAP {
                let _ = rh.ring.drain_into(sink);
                rh.cached_head = rh.ring.head.load(Ordering::Acquire);
                if t.wrapping_sub(rh.cached_head) >= RING_CAP {
                    sink.write_failed.store(true, Ordering::Release);
                    return;
                }
            }
        }
        let w0 = start_ticks | (u64::from(label_id) << 48);
        let w1 = (u64::from(task_id_u32) << 32) | (dur_ticks & 0xffff_ffff);
        let slot = &rh.ring.slots[t & RING_MASK];
        slot[0].store(w0, Ordering::Relaxed);
        slot[1].store(w1, Ordering::Relaxed);
        let next_t = t.wrapping_add(1);
        rh.ring.tail.store(next_t, Ordering::Release);
        rh.local_tail = next_t;
    } else {
        emit_wide_poll(rh, sink, start_ticks, dur_ticks, task_id, label_id);
    }
}

impl TaskStitchRecorder {
    /// Opens the path specified by `HOTLAP_STITCH_LOG`, returning `Ok(None)` when unset or empty.
    ///
    /// Set `HOTLAP_STITCH_MODE=summary` to enable zero-disk summary-only aggregation during polls.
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
        let summary_only =
            std::env::var(STITCH_MODE_ENV).is_ok_and(|v| v.trim().eq_ignore_ascii_case("summary"));
        Self::to_path(path).map(|rec| Some(rec.with_summary_only(summary_only)))
    }

    /// Creates a stitch recorder writing binary `HSTL` v2 poll chunks to `path`.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if `path` cannot be created or initialized.
    pub fn to_path(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(&path)?;
        Ok(Self {
            sink: Arc::new(SharedSink::new(file)?),
            alive: Arc::new(()),
            labels: Arc::new(LabelTable::new()),
            path,
            lifecycle_events: false,
        })
    }

    /// Enables zero-disk summary-only mode: worker rings fold directly into bounded in-process
    /// sketches without writing poll records to disk, emitting one compact `TAG_SUMMARY_SNAPSHOT`
    /// record on [`TaskStitchRecorder::flush`].
    #[must_use]
    pub fn with_summary_only(self, enabled: bool) -> Self {
        self.sink.summary_only.store(enabled, Ordering::Release);
        self
    }

    /// Enables optional `spawn` and `terminate` lifecycle records alongside poll intervals.
    ///
    /// Disabled by default so poll-only `HOTLAP_STITCH_LOG` captures stay minimal.
    #[must_use]
    pub fn with_lifecycle_events(mut self, enabled: bool) -> Self {
        self.lifecycle_events = enabled;
        self
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(feature = "tracing")]
    pub(crate) fn span_sink(&self) -> SpanSink {
        self.sink
            .provenance_flags
            .fetch_or(HSTL_FLAG_TRACING_SPANS, Ordering::Release);
        SpanSink {
            sink: Arc::clone(&self.sink),
            alive: Arc::clone(&self.alive),
        }
    }

    /// Wraps `future` so every poll interval is recorded under `label` on stable Rust.
    ///
    /// Interns `label` once when called rather than per poll, and works on `block_on` root futures,
    /// spawned tasks, nested instrumented futures, and zero-disk summary mode.
    pub fn instrument<F: Future>(
        &self,
        label: impl Into<String>,
        future: F,
    ) -> InstrumentedFuture<F> {
        self.sink
            .provenance_flags
            .fetch_or(HSTL_FLAG_INSTRUMENTED_FUTURES, Ordering::Release);
        let raw = label.into();
        let label_id = self.sink.intern_label(&raw);
        InstrumentedFuture {
            sink: Arc::clone(&self.sink),
            alive: Arc::clone(&self.alive),
            label_id,
            future,
        }
    }

    /// Spawns `future` on the current Tokio runtime instrumented with `label` on stable Rust.
    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    pub fn spawn<F>(
        &self,
        label: impl Into<String>,
        future: F,
    ) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        tokio::spawn(self.instrument(label, future))
    }

    /// Labels subsequent polls of a live task spawned on the instrumented runtime.
    pub fn register_label(&self, task_id: u64, label: impl Into<String>) {
        if !self.labels.contains_task(task_id) {
            return;
        }
        let raw = label.into();
        if let Some(label_id) = self.sink.intern_label(&raw) {
            self.labels.set_label_id(task_id, label_id);
        }
    }

    /// Flushes buffered interval chunks, summary snapshots, and lifecycle records to disk.
    ///
    /// Call this explicitly during shutdown when storing the recorder in a
    /// `static OnceLock<TaskStitchRecorder>`, because `Drop` does not run on process exit.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if a lock is poisoned, flushing fails, or an earlier background
    /// write failed.
    pub fn flush(&self) -> io::Result<()> {
        self.sink.flush_all()
    }

    /// Installs `on_task_spawn`, `on_task_terminate`, `on_before_task_poll`, and
    /// `on_after_task_poll` hooks on `builder`.
    ///
    /// Requires the `runtime-hooks` feature (or `runtime-hooks-if-unstable`)
    /// and compiling with `RUSTFLAGS="--cfg tokio_unstable"`.
    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    pub fn install<'a>(
        &self,
        builder: &'a mut tokio::runtime::Builder,
    ) -> &'a mut tokio::runtime::Builder {
        self.sink
            .provenance_flags
            .fetch_or(HSTL_FLAG_RUNTIME_HOOKS, Ordering::Release);
        let emit_lifecycle = self.lifecycle_events;
        let spawn_labels = Arc::clone(&self.labels);
        let spawn_sink = emit_lifecycle.then(|| Arc::clone(&self.sink));
        let terminate_labels = Arc::clone(&self.labels);
        let terminate_sink_id = self.sink.id;
        let terminate_sink = emit_lifecycle.then(|| Arc::clone(&self.sink));
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let before_sink = Arc::clone(&self.sink);
        let after_labels = Arc::clone(&self.labels);
        let after_sink = Arc::clone(&self.sink);
        let after_alive = Arc::clone(&self.alive);

        builder
            .on_task_spawn(move |meta| {
                let id = task_id_u64(meta.id());
                spawn_labels.on_spawn(id);
                if let Some(sink) = &spawn_sink {
                    sink.write_spawn(id, || {
                        TLS_HOT.with(|tls| {
                            tls.state
                                .borrow_mut()
                                .resolve_location_label(sink, meta.spawned_at())
                        })
                    });
                }
            })
            .on_task_terminate(move |meta| {
                let id = task_id_u64(meta.id());
                terminate_labels.on_terminate(id);
                TLS_HOT.with(|tls| {
                    tls.state.borrow_mut().evict_label(terminate_sink_id, id);
                    if let Some(sink) = &terminate_sink {
                        sink.write_terminate(id);
                    }
                });
            })
            .on_before_task_poll(move |_meta| {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let start_raw = raw_monotonic_ticks();
                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                let start_raw = before_sink.now_ticks_raw();
                TLS_HOT.with(|tls| tls.push_poll(start_raw));
            })
            .on_after_task_poll(move |meta| {
                let end_raw = after_sink.now_ticks_raw();
                let raw_id = meta.id();
                let has_custom = after_labels.custom_label_count.load(Ordering::Acquire) != 0;
                TLS_HOT.with(|tls| {
                    let Some(start_raw) = tls.pop_poll() else {
                        return;
                    };
                    let start_ticks = after_sink.elapsed_ticks(start_raw);
                    let dur_ticks = end_raw.saturating_sub(start_raw);
                    let state = &mut *tls.state.borrow_mut();
                    let task_id = state.resolve_task_id(raw_id);
                    let label_id = if has_custom {
                        state.lookup_custom_label(after_sink.id, &after_labels, task_id)
                    } else {
                        None
                    };
                    let Some(label_id) = label_id
                        .or_else(|| state.resolve_location_label(&after_sink, meta.spawned_at()))
                    else {
                        return;
                    };
                    let ring_idx = state.ring_idx_for(&after_sink, &after_alive);
                    let rh = &mut state.rings[ring_idx];
                    record_poll_to_ring(rh, &after_sink, start_ticks, dur_ticks, task_id, label_id);
                });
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

    #[derive(Default)]
    struct DecodedStream {
        flags: u8,
        labels: Vec<String>,
        tids: Vec<u64>,
        polls: Vec<(u64, u128, u64, u64, String)>,
        #[cfg(all(
            any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
            tokio_unstable
        ))]
        spawns: usize,
        #[cfg(all(
            any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
            tokio_unstable
        ))]
        terminates: usize,
        summary_snapshots: usize,
        summary_tasks: Vec<(u64, u32)>,
    }

    fn decode_hstl_v2(bytes: &[u8]) -> DecodedStream {
        assert!(bytes.len() >= HSTL_HEADER_LEN, "short HSTL v2 header");
        assert_eq!(&bytes[0..4], HSTL_MAGIC);
        assert_eq!(bytes[4], HSTL_VERSION);
        let base_unix_ns = u128::from_le_bytes(bytes[8..24].try_into().unwrap());
        let numer = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let denom = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        assert!(numer > 0 && denom > 0);
        let mut out = DecodedStream {
            flags: bytes[5],
            ..DecodedStream::default()
        };
        let mut pos = HSTL_HEADER_LEN;
        while pos < bytes.len() {
            match bytes[pos] {
                TAG_LABEL_DEF | TAG_RAYON_LABEL_DEF => {
                    let id = u32::from_le_bytes(bytes[pos + 1..pos + 5].try_into().unwrap());
                    let len = usize::from(u16::from_le_bytes(
                        bytes[pos + 5..pos + 7].try_into().unwrap(),
                    ));
                    let text = std::str::from_utf8(&bytes[pos + 7..pos + 7 + len])
                        .expect("utf8 label")
                        .to_owned();
                    assert_eq!(id as usize, out.labels.len());
                    out.labels.push(text);
                    pos += 7 + len;
                }
                TAG_TID_DEF => {
                    let idx = u16::from_le_bytes(bytes[pos + 1..pos + 3].try_into().unwrap());
                    let tid = u64::from_le_bytes(bytes[pos + 3..pos + 11].try_into().unwrap());
                    assert_eq!(usize::from(idx), out.tids.len());
                    out.tids.push(tid);
                    pos += 11;
                }
                TAG_POLL_CHUNK_16 => {
                    pos += decode_poll_chunk(&bytes[pos..], base_unix_ns, numer, denom, &mut out);
                }
                TAG_POLL_WIDE => {
                    let label_id = u32::from_le_bytes(bytes[pos + 1..pos + 5].try_into().unwrap());
                    let tid = u64::from_le_bytes(bytes[pos + 5..pos + 13].try_into().unwrap());
                    let task_id = u64::from_le_bytes(bytes[pos + 13..pos + 21].try_into().unwrap());
                    let start_ns =
                        u128::from_le_bytes(bytes[pos + 21..pos + 37].try_into().unwrap());
                    let dur_ns = u64::from_le_bytes(bytes[pos + 37..pos + 45].try_into().unwrap());
                    out.polls.push((
                        tid,
                        start_ns,
                        dur_ns,
                        task_id,
                        out.labels[label_id as usize].clone(),
                    ));
                    pos += 45;
                }
                #[cfg(all(
                    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                    tokio_unstable
                ))]
                TAG_SPAWN => {
                    let label_id = u32::from_le_bytes(bytes[pos + 1..pos + 5].try_into().unwrap());
                    assert!((label_id as usize) < out.labels.len());
                    out.spawns += 1;
                    pos += 37;
                }
                #[cfg(all(
                    any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
                    tokio_unstable
                ))]
                TAG_TERMINATE => {
                    out.terminates += 1;
                    pos += 33;
                }
                TAG_SUMMARY_SNAPSHOT => {
                    let payload_len =
                        u32::from_le_bytes(bytes[pos + 1..pos + 5].try_into().unwrap()) as usize;
                    let body = &bytes[pos + 5..pos + 5 + payload_len];
                    decode_summary_snapshot(body, &mut out);
                    out.summary_snapshots += 1;
                    pos += 5 + payload_len;
                }
                other => panic!("unexpected tag {other} at offset {pos}"),
            }
        }
        out
    }

    fn decode_poll_chunk(
        slice: &[u8],
        base_unix_ns: u128,
        numer: u32,
        denom: u32,
        out: &mut DecodedStream,
    ) -> usize {
        let tid_idx = u16::from_le_bytes(slice[2..4].try_into().unwrap());
        let count = u32::from_le_bytes(slice[4..8].try_into().unwrap()) as usize;
        let base_ticks = u64::from_le_bytes(slice[8..16].try_into().unwrap());
        let tid = out.tids[usize::from(tid_idx)];
        let mut pos = 16;
        for _ in 0..count {
            let start_off = u32::from_le_bytes(slice[pos..pos + 4].try_into().unwrap());
            let dur_ticks = u32::from_le_bytes(slice[pos + 4..pos + 8].try_into().unwrap());
            let task_id = u32::from_le_bytes(slice[pos + 8..pos + 12].try_into().unwrap());
            let label_id = u32::from_le_bytes(slice[pos + 12..pos + 16].try_into().unwrap());
            let start_ns = base_unix_ns.saturating_add(ticks_to_ns_u128(
                base_ticks + u64::from(start_off),
                numer,
                denom,
            ));
            let dur_ns = ticks_to_ns_u64(u64::from(dur_ticks), numer, denom);
            out.polls.push((
                tid,
                start_ns,
                dur_ns,
                u64::from(task_id),
                out.labels[label_id as usize].clone(),
            ));
            pos += 16;
        }
        pos
    }

    fn decode_summary_snapshot(body: &[u8], out: &mut DecodedStream) {
        let mut cur = 16_usize; // spawn_events + terminate_events
        let worker_count = u32::from_le_bytes(body[cur..cur + 4].try_into().unwrap()) as usize;
        cur += 4 + worker_count * 32;
        let task_count = u32::from_le_bytes(body[cur..cur + 4].try_into().unwrap()) as usize;
        cur += 4;
        for _ in 0..task_count {
            let task_id = u64::from_le_bytes(body[cur..cur + 8].try_into().unwrap());
            let label_id = u32::from_le_bytes(body[cur + 8..cur + 12].try_into().unwrap());
            let mode = body[cur + 76];
            cur += 77;
            match mode {
                0 => {
                    let sc =
                        usize::from(u16::from_le_bytes(body[cur..cur + 2].try_into().unwrap()));
                    cur += 2 + sc * 4;
                    let lc =
                        usize::from(u16::from_le_bytes(body[cur..cur + 2].try_into().unwrap()));
                    cur += 2 + lc * 8;
                }
                1 => {
                    let nc =
                        usize::from(u16::from_le_bytes(body[cur..cur + 2].try_into().unwrap()));
                    cur += 2 + nc * 6;
                }
                other => panic!("unexpected summary mode {other}"),
            }
            out.summary_tasks.push((task_id, label_id));
        }
        assert_eq!(cur, body.len());
    }

    #[test]
    fn creates_log_and_flushes_cleanly() {
        let dir = unique_temp_dir("basic");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        recorder.register_label(7, "worker_task");
        recorder.flush().expect("flush recorder");
        assert_eq!(recorder.path(), log_path);
        assert!(log_path.is_file());
        let bytes = std::fs::read(&log_path).expect("read header");
        assert_eq!(bytes.len(), HSTL_HEADER_LEN);
        assert_eq!(&bytes[0..4], HSTL_MAGIC);
        assert_eq!(bytes[4], HSTL_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_returns_error_when_writer_lock_is_poisoned_or_background_write_failed() {
        let dir = unique_temp_dir("poison");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        recorder.sink.write_failed.store(true, Ordering::Release);
        assert!(recorder.flush().is_err());

        let log_path2 = dir.join("stitch2.hstl");
        let recorder2 = TaskStitchRecorder::to_path(&log_path2).expect("create recorder");
        let clone = recorder2.clone();
        let _ = std::thread::spawn(move || {
            let _guard = clone.sink.writer.lock().expect("lock writer");
            panic!("poison writer lock");
        })
        .join();
        assert!(recorder2.flush().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instruments_future_without_tokio_runtime() {
        let dir = unique_temp_dir("instrument-manual");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let mut fut = std::pin::pin!(recorder.instrument("manual_op", async { 99_u32 }));
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(99));
        recorder.flush().expect("flush recorder");
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        assert_eq!(decoded.polls.len(), 1);
        assert_eq!(decoded.polls[0].4, "manual_op");
        assert_eq!(decoded.flags, HSTL_FLAG_INSTRUMENTED_FUTURES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alternating_live_recorders_reuse_rings_without_eviction() {
        let dir = unique_temp_dir("ring-reuse");
        let rec_a = TaskStitchRecorder::to_path(dir.join("a.hstl")).expect("create rec_a");
        let rec_b = TaskStitchRecorder::to_path(dir.join("b.hstl")).expect("create rec_b");
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let (ptr_a, ptr_b, dropped_a_id) = {
            let mut first_a = std::pin::pin!(rec_a.instrument("a1", async {}));
            assert_eq!(first_a.as_mut().poll(&mut cx), Poll::Ready(()));
            let mut first_b = std::pin::pin!(rec_b.instrument("b1", async {}));
            assert_eq!(first_b.as_mut().poll(&mut cx), Poll::Ready(()));

            let (ptr_a, ptr_b) = TLS_HOT.with(|tls| {
                let state = tls.state.borrow();
                let a = state
                    .rings
                    .iter()
                    .find(|rh| rh.sink_id == rec_a.sink.id)
                    .map(|rh| Arc::as_ptr(&rh.ring))
                    .expect("ring a present");
                let b = state
                    .rings
                    .iter()
                    .find(|rh| rh.sink_id == rec_b.sink.id)
                    .map(|rh| Arc::as_ptr(&rh.ring))
                    .expect("ring b present");
                (a, b)
            });

            let mut second_a = std::pin::pin!(rec_a.instrument("a2", async {}));
            assert_eq!(second_a.as_mut().poll(&mut cx), Poll::Ready(()));
            let mut second_b = std::pin::pin!(rec_b.instrument("b2", async {}));
            assert_eq!(second_b.as_mut().poll(&mut cx), Poll::Ready(()));

            TLS_HOT.with(|tls| {
                let state = tls.state.borrow();
                let a = state
                    .rings
                    .iter()
                    .find(|rh| rh.sink_id == rec_a.sink.id)
                    .map(|rh| Arc::as_ptr(&rh.ring))
                    .expect("ring a still present");
                let b = state
                    .rings
                    .iter()
                    .find(|rh| rh.sink_id == rec_b.sink.id)
                    .map(|rh| Arc::as_ptr(&rh.ring))
                    .expect("ring b still present");
                assert_eq!(a, ptr_a);
                assert_eq!(b, ptr_b);
            });

            (ptr_a, ptr_b, rec_a.sink.id)
        };
        let _ = (ptr_a, ptr_b);
        drop(rec_a);

        let rec_c = TaskStitchRecorder::to_path(dir.join("c.hstl")).expect("create rec_c");
        let mut fut_c = std::pin::pin!(rec_c.instrument("c1", async {}));
        assert_eq!(fut_c.as_mut().poll(&mut cx), Poll::Ready(()));

        TLS_HOT.with(|tls| {
            let state = tls.state.borrow();
            assert!(!state.rings.iter().any(|rh| rh.sink_id == dropped_a_id));
            assert!(state.rings.iter().any(|rh| rh.sink_id == rec_b.sink.id));
            assert!(state.rings.iter().any(|rh| rh.sink_id == rec_c.sink.id));
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_poll_to_ring_sets_write_failed_when_still_full_after_drain() {
        let dir = unique_temp_dir("ring-overflow");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let clone = recorder.clone();
        let _ = std::thread::spawn(move || {
            let _guard = clone.sink.writer.lock().expect("lock writer");
            panic!("poison writer lock");
        })
        .join();

        let ring = Arc::new(ThreadRing::new(1, 0, true));
        ring.head.store(0, Ordering::Release);
        ring.tail.store(RING_CAP, Ordering::Release);
        let mut rh = ThreadRingHandle {
            sink_id: recorder.sink.id,
            sink: Arc::clone(&recorder.sink),
            sink_alive: Arc::downgrade(&recorder.alive),
            ring: Arc::clone(&ring),
            local_tail: RING_CAP,
            cached_head: 0,
        };

        record_poll_to_ring(&mut rh, &recorder.sink, 10, 5, 1, 0);
        assert!(recorder.sink.write_failed.load(Ordering::Acquire));
        assert_eq!(ring.tail.load(Ordering::Acquire), RING_CAP);
        assert_eq!(rh.local_tail, RING_CAP);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_only_toggle_emits_tid_def_before_chunks() {
        let dir = unique_temp_dir("summary-toggle");
        let log_path = dir.join("stitch.hstl");
        let summary_rec = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_summary_only(true);
        let raw_rec = summary_rec.clone();
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let mut f1 = std::pin::pin!(summary_rec.instrument("summary_op", async {}));
        assert_eq!(f1.as_mut().poll(&mut cx), Poll::Ready(()));

        let raw_rec = raw_rec.with_summary_only(false);
        let mut f2 = std::pin::pin!(raw_rec.instrument("raw_op", async {}));
        assert_eq!(f2.as_mut().poll(&mut cx), Poll::Ready(()));

        raw_rec.flush().expect("flush toggled recorder");
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        assert_eq!(decoded.tids.len(), 1);
        assert_eq!(decoded.polls.len(), 2);
        assert_eq!(decoded.flags, HSTL_FLAG_INSTRUMENTED_FUTURES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "rayon-jobs")]
    #[test]
    fn identical_job_and_future_names_keep_distinct_label_ids() {
        let dir = unique_temp_dir("mixed-labels");
        let path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&path).unwrap();
        let job = recorder.rayon_job_label("same").unwrap();
        job.run(1, || {});
        let mut future = std::pin::pin!(recorder.instrument("same", async {}));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_ready());
        recorder.flush().unwrap();
        let bytes = std::fs::read(path).unwrap();
        let log = decode_hstl_v2(&bytes);
        assert_eq!(log.labels, ["same", "same"]);
        assert_eq!(bytes[32], TAG_RAYON_LABEL_DEF);
        assert_eq!(log.polls.len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "rayon-jobs")]
    #[test]
    fn summary_groups_rayon_jobs_by_label() {
        let dir = unique_temp_dir("summary-rayon-jobs");
        let path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&path)
            .unwrap()
            .with_summary_only(true);
        let label = recorder.rayon_job_label("work").unwrap();
        for id in 1..=16 {
            label.run(id, || {});
        }
        recorder.flush().unwrap();
        let decoded = decode_hstl_v2(&std::fs::read(path).unwrap());
        assert_eq!(decoded.summary_tasks.len(), 1);
        assert_eq!(decoded.summary_tasks[0].0, 0);
    }

    #[test]
    fn summary_preserves_distinct_labels_on_task_zero_and_upgrades_default_labels() {
        let dir = unique_temp_dir("summary-multi-label");
        let log_path = dir.join("stitch-summary.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_summary_only(true);
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let mut f1 = std::pin::pin!(recorder.instrument("alpha", async {}));
        assert_eq!(f1.as_mut().poll(&mut cx), Poll::Ready(()));
        let mut f2 = std::pin::pin!(recorder.instrument("beta", async {}));
        assert_eq!(f2.as_mut().poll(&mut cx), Poll::Ready(()));
        recorder.flush().expect("flush summary");

        let bytes = std::fs::read(&log_path).expect("read summary log");
        let decoded = decode_hstl_v2(&bytes);
        assert_eq!(decoded.summary_snapshots, 1);
        assert_eq!(decoded.summary_tasks.len(), 2);
        let names: Vec<&str> = decoded
            .summary_tasks
            .iter()
            .map(|&(task_id, label_id)| {
                assert_eq!(task_id, 0);
                decoded.labels[label_id as usize].as_str()
            })
            .collect();
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"beta"));

        let mut summary = InProcessSummary::default();
        summary.record_poll(1, 7, 0, true, 100);
        summary.record_poll(1, 7, 1, false, 200);
        summary.record_poll(1, 7, 2, false, 300);
        assert_eq!(summary.tasks.len(), 2);
        assert_eq!(summary.tasks.get(&(7, 1)).expect("custom label").count, 2);
        assert_eq!(summary.tasks.get(&(7, 2)).expect("second label").count, 1);
        assert!(!summary.tasks.contains_key(&(7, 0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    #[test]
    fn instruments_block_on_root_future_and_records_polls() {
        let dir = unique_temp_dir("instrument-root");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime");
        let val = rt.block_on(recorder.instrument("root_op", async {
            tokio::task::yield_now().await;
            42_u32
        }));
        assert_eq!(val, 42);
        drop(rt);
        recorder.flush().expect("flush recorder");
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        let root_polls: Vec<_> = decoded.polls.iter().filter(|p| p.4 == "root_op").collect();
        assert!(
            root_polls.len() >= 2,
            "expected at least 2 polls for root future across yield_now, got {}",
            root_polls.len()
        );
        assert!(root_polls.iter().all(|p| p.3 == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    #[test]
    fn spawns_instrumented_task_with_task_id() {
        let dir = unique_temp_dir("instrument-spawn");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime");
        let (out, expected_id) = rt.block_on(async {
            let handle = recorder.spawn("spawned_worker", async {
                tokio::task::yield_now().await;
                "ok"
            });
            let id = task_id_u64(handle.id());
            let out = handle.await.expect("spawned task");
            (out, id)
        });
        assert_eq!(out, "ok");
        assert_ne!(expected_id, 0);
        drop(rt);
        recorder.flush().expect("flush recorder");
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        let task_polls: Vec<_> = decoded
            .polls
            .iter()
            .filter(|p| p.4 == "spawned_worker")
            .collect();
        assert!(
            task_polls.len() >= 2,
            "expected at least 2 polls for spawned task, got {}",
            task_polls.len()
        );
        assert!(
            task_polls.iter().all(|p| p.3 == expected_id),
            "expected task_id {expected_id}, got {task_polls:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    #[test]
    fn instruments_nested_futures_without_refcell_reentrancy() {
        let dir = unique_temp_dir("instrument-nested");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime");
        let out = rt.block_on(recorder.instrument("outer_op", async {
            let inner = recorder
                .instrument("inner_op", async {
                    tokio::task::yield_now().await;
                    7_u32
                })
                .await;
            inner + 1
        }));
        assert_eq!(out, 8);
        drop(rt);
        recorder.flush().expect("flush recorder");
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        let outer_count = decoded.polls.iter().filter(|p| p.4 == "outer_op").count();
        let inner_count = decoded.polls.iter().filter(|p| p.4 == "inner_op").count();
        assert!(
            outer_count >= 2,
            "expected >= 2 outer polls, got {outer_count}"
        );
        assert!(
            inner_count >= 2,
            "expected >= 2 inner polls, got {inner_count}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    #[test]
    fn summary_mode_preserves_nested_instrumented_labels() {
        let dir = unique_temp_dir("summary-nested");
        let log_path = dir.join("stitch-summary.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_summary_only(true);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime");
        let spawned_id = rt.block_on(async {
            let inner_rec = recorder.clone();
            let handle = recorder.spawn("outer_task", async move {
                inner_rec
                    .instrument("inner_op", async {
                        tokio::task::yield_now().await;
                    })
                    .await;
            });
            let id = task_id_u64(handle.id());
            handle.await.expect("spawned task");
            id
        });
        drop(rt);
        recorder.flush().expect("flush summary");
        let bytes = std::fs::read(&log_path).expect("read summary log");
        let decoded = decode_hstl_v2(&bytes);
        let labels_for_task: Vec<&str> = decoded
            .summary_tasks
            .iter()
            .filter(|&&(tid, _)| tid == spawned_id)
            .map(|&(_, lid)| decoded.labels[lid as usize].as_str())
            .collect();
        assert!(labels_for_task.contains(&"outer_task"));
        assert!(labels_for_task.contains(&"inner_op"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(
        feature = "runtime-metrics",
        feature = "runtime-hooks",
        feature = "runtime-hooks-if-unstable"
    ))]
    #[test]
    fn instrument_summary_only_mode_writes_compact_snapshot_without_poll_chunks() {
        let dir = unique_temp_dir("instrument-summary");
        let log_path = dir.join("stitch-summary.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_summary_only(true);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build runtime");
        rt.block_on(async {
            let handle = recorder.spawn("hot_loop", async {
                for _ in 0..2_500 {
                    tokio::task::yield_now().await;
                }
            });
            handle.await.expect("spawned task");
        });
        let pre_flush_len = std::fs::metadata(&log_path).expect("stat").len();
        assert!(
            pre_flush_len < 1024,
            "summary_only mode should not stream poll chunks to disk, got {pre_flush_len} B"
        );
        drop(rt);
        recorder.flush().expect("flush summary");
        let bytes = std::fs::read(&log_path).expect("read summary log");
        let decoded = decode_hstl_v2(&bytes);
        assert!(decoded.polls.is_empty(), "expected no raw poll chunks");
        assert_eq!(decoded.summary_snapshots, 1);
        assert!(
            decoded.labels.iter().any(|l| l == "hot_loop"),
            "expected hot_loop label in summary log, got {:?}",
            decoded.labels
        );
        assert!(
            bytes.len() < 4096,
            "expected tiny snapshot for 2,501 polls, got {} bytes",
            bytes.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[test]
    fn installs_hooks_and_records_poll_interval() {
        let dir = unique_temp_dir("poll");
        let log_path = dir.join("stitch.hstl");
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
            assert!(recorder.labels.is_empty());
            assert_eq!(
                recorder.labels.custom_label_count.load(Ordering::Acquire),
                0
            );
        });
        drop(rt);
        recorder.flush().expect("flush recorder");
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        assert!(
            decoded.polls.iter().any(|p| p.4 == "db\u{8}query\u{1f}"),
            "expected custom label with control bytes preserved, got: {:?}",
            decoded.labels
        );
        assert_eq!(decoded.spawns, 0, "lifecycle events should be opt-in");
        assert_eq!(decoded.terminates, 0, "lifecycle events should be opt-in");
        assert!(
            !decoded.labels.iter().any(|l| l == "late"),
            "post-terminate register_label should be ignored"
        );
        assert_eq!(bytes[5], HSTL_FLAG_RUNTIME_HOOKS);
        assert_eq!(decoded.flags, HSTL_FLAG_RUNTIME_HOOKS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[test]
    fn records_optional_lifecycle_events_without_block_on_inflation() {
        let dir = unique_temp_dir("lifecycle");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_lifecycle_events(true);
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        rt.block_on(async {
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
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl_v2(&bytes);
        assert_eq!(decoded.spawns, 1, "expected exactly 1 spawned task");
        assert_eq!(decoded.terminates, 1, "expected exactly 1 terminate");
        assert!(decoded.polls.len() >= 2, "expected yield_now polls");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[test]
    fn flushes_thread_local_buffers_before_runtime_drop_and_refreshes_labels() {
        let dir = unique_temp_dir("flush-live");
        let log_path = dir.join("stitch.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        let rec_in_task = recorder.clone();
        rt.block_on(async move {
            let task = tokio::spawn(async move {
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
            });
            let id = task_id_u64(task.id());
            tokio::task::yield_now().await;
            rec_in_task.register_label(id, "phase_one");
            tokio::task::yield_now().await;
            rec_in_task.register_label(id, "phase_two");
            task.await.expect("spawned task");
            rec_in_task.flush().expect("live flush");
            let bytes = std::fs::read(&log_path).expect("read stitch log");
            let decoded = decode_hstl_v2(&bytes);
            assert!(
                decoded
                    .polls
                    .iter()
                    .any(|p| p.4 == "phase_one" || p.4 == "phase_two"),
                "expected refreshed label in flushed output: {:?}",
                decoded.labels
            );
            assert!(
                decoded.polls.len() >= 3,
                "expected buffered polls flushed before runtime drop, got {}",
                decoded.polls.len()
            );
        });
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(all(
        any(feature = "runtime-hooks", feature = "runtime-hooks-if-unstable"),
        tokio_unstable
    ))]
    #[test]
    fn summary_only_mode_emits_zero_poll_chunks_and_writes_compact_snapshot_on_flush() {
        let dir = unique_temp_dir("summary-mode");
        let log_path = dir.join("stitch-summary.hstl");
        let recorder = TaskStitchRecorder::to_path(&log_path)
            .expect("create recorder")
            .with_summary_only(true)
            .with_lifecycle_events(true);
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        rt.block_on(async {
            let task = tokio::spawn(async {
                for _ in 0..2_500 {
                    tokio::task::yield_now().await;
                }
            });
            task.await.expect("spawned task");
        });
        // Before flush, only the 32-byte header (plus any label def buffered in BufWriter) is on disk.
        let pre_flush_len = std::fs::metadata(&log_path).expect("stat").len();
        assert!(
            pre_flush_len < 1024,
            "summary_only mode should not stream poll chunks to disk, got {pre_flush_len} B"
        );
        drop(rt);
        recorder.flush().expect("flush summary");
        let bytes = std::fs::read(&log_path).expect("read summary log");
        let decoded = decode_hstl_v2(&bytes);
        assert!(decoded.polls.is_empty(), "expected no raw poll chunks");
        assert_eq!(decoded.summary_snapshots, 1);
        assert!(
            bytes.len() < 4096,
            "expected tiny snapshot for 2,501 polls, got {} bytes",
            bytes.len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
