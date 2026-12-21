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
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
#[cfg(tokio_unstable)]
use std::time::{SystemTime, UNIX_EPOCH};

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";

const LABEL_SHARDS: usize = 16;
#[cfg(tokio_unstable)]
const TLS_LABEL_CACHE_SLOTS: usize = 64;
#[cfg(tokio_unstable)]
const THREAD_BUF_FLUSH_BYTES: usize = 16 * 1024;
#[cfg(tokio_unstable)]
const THREAD_BUF_MAX_RETAINED_BYTES: usize = 64 * 1024;

static NEXT_SINK_ID: AtomicU64 = AtomicU64::new(1);

struct SharedSink {
    #[cfg_attr(not(tokio_unstable), allow(dead_code))]
    id: u64,
    writer: Arc<Mutex<BufWriter<File>>>,
    thread_buffers: Mutex<Vec<Weak<Mutex<Vec<u8>>>>>,
}

impl SharedSink {
    fn new(file: File) -> Self {
        Self {
            id: NEXT_SINK_ID.fetch_add(1, Ordering::Relaxed),
            writer: Arc::new(Mutex::new(BufWriter::with_capacity(64 * 1024, file))),
            thread_buffers: Mutex::new(Vec::new()),
        }
    }

    #[cfg(tokio_unstable)]
    fn register_thread_buffer(&self, buf: &Arc<Mutex<Vec<u8>>>) {
        if let Ok(mut list) = self.thread_buffers.lock() {
            list.retain(|weak| weak.strong_count() > 0);
            list.push(Arc::downgrade(buf));
        }
    }

    fn flush_all(&self) -> io::Result<()> {
        let live_buffers: Vec<Arc<Mutex<Vec<u8>>>> = {
            let mut list = self
                .thread_buffers
                .lock()
                .map_err(|_| io::Error::other("task stitch buffer registry lock poisoned"))?;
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

        for tbuf in live_buffers {
            let mut buf = tbuf
                .lock()
                .map_err(|_| io::Error::other("task stitch thread buffer lock poisoned"))?;
            if !buf.is_empty() {
                let mut writer = self
                    .writer
                    .lock()
                    .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
                writer.write_all(&buf)?;
                buf.clear();
            }
        }

        let mut writer = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("task stitch writer lock poisoned"))?;
        writer.flush()
    }
}

struct LabelTable {
    shards: [Mutex<HashMap<u64, Option<Arc<str>>>>; LABEL_SHARDS],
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
    fn shard_for(&self, task_id: u64) -> &Mutex<HashMap<u64, Option<Arc<str>>>> {
        let idx = ((task_id ^ (task_id >> 4)) as usize) & (LABEL_SHARDS - 1);
        &self.shards[idx]
    }

    #[cfg(tokio_unstable)]
    fn on_spawn(&self, task_id: u64) {
        if let Ok(mut guard) = self.shard_for(task_id).lock() {
            guard.entry(task_id).or_insert(None);
        }
    }

    #[cfg(tokio_unstable)]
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

    fn register_label(&self, task_id: u64, label: impl Into<String>) {
        if let Ok(mut guard) = self.shard_for(task_id).lock()
            && let Some(slot) = guard.get_mut(&task_id)
        {
            let raw = label.into();
            let escaped: Arc<str> = Arc::from(escape_json_str(&raw));
            if slot.replace(escaped).is_none() {
                self.custom_label_count.fetch_add(1, Ordering::Release);
            }
            self.label_version.fetch_add(1, Ordering::Release);
        }
    }

    #[cfg(tokio_unstable)]
    fn get_custom_label(&self, task_id: u64) -> Option<Arc<str>> {
        self.shard_for(task_id)
            .lock()
            .ok()
            .and_then(|guard| guard.get(&task_id).and_then(Clone::clone))
    }

    #[cfg(all(tokio_unstable, test))]
    fn is_empty(&self) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.lock().map(|g| g.is_empty()).unwrap_or(false))
    }
}

#[derive(Clone)]
pub struct TaskStitchRecorder {
    sink: Arc<SharedSink>,
    labels: Arc<LabelTable>,
    path: PathBuf,
    lifecycle_events: bool,
}

#[cfg(tokio_unstable)]
struct ThreadBuffer {
    sink_id: u64,
    writer: Arc<Mutex<BufWriter<File>>>,
    buf: Arc<Mutex<Vec<u8>>>,
}

#[cfg(tokio_unstable)]
impl Drop for ThreadBuffer {
    fn drop(&mut self) {
        if let Ok(mut buf) = self.buf.lock()
            && !buf.is_empty()
        {
            if let Ok(mut writer) = self.writer.lock() {
                let _ = writer.write_all(&buf);
                let _ = writer.flush();
            }
            buf.clear();
        }
    }
}

#[cfg(tokio_unstable)]
struct LabelCacheSlot {
    sink_id: u64,
    version: u64,
    task_id: u64,
    label: Option<Arc<str>>,
}

#[cfg(tokio_unstable)]
impl LabelCacheSlot {
    fn empty() -> Self {
        Self {
            sink_id: 0,
            version: 0,
            task_id: 0,
            label: None,
        }
    }
}

#[cfg(tokio_unstable)]
struct ThreadLocalState {
    tid_poll_prefix: Vec<u8>,
    buffers: Vec<ThreadBuffer>,
    last_sink_id: u64,
    last_buf_idx: usize,
    label_cache: Vec<LabelCacheSlot>,
}

#[cfg(tokio_unstable)]
impl ThreadLocalState {
    const fn new() -> Self {
        Self {
            tid_poll_prefix: Vec::new(),
            buffers: Vec::new(),
            last_sink_id: 0,
            last_buf_idx: 0,
            label_cache: Vec::new(),
        }
    }

    fn ensure_tid_prefix(&mut self) {
        if self.tid_poll_prefix.is_empty() {
            let tid = current_os_tid();
            self.tid_poll_prefix.reserve(32);
            self.tid_poll_prefix.extend_from_slice(b"{\"tid\":");
            push_u64(&mut self.tid_poll_prefix, tid);
            self.tid_poll_prefix.extend_from_slice(b",\"start_ns\":");
        }
    }

    fn buffer_for(&mut self, sink: &Arc<SharedSink>) -> &ThreadBuffer {
        if self.last_sink_id == sink.id && self.last_buf_idx < self.buffers.len() {
            return &self.buffers[self.last_buf_idx];
        }
        // Reclaim buffers whose recorder and runtime hooks have both been dropped.
        self.buffers.retain(|tb| Arc::strong_count(&tb.writer) > 1);
        if let Some(idx) = self.buffers.iter().position(|tb| tb.sink_id == sink.id) {
            self.last_sink_id = sink.id;
            self.last_buf_idx = idx;
            return &self.buffers[idx];
        }
        let buf = Arc::new(Mutex::new(Vec::with_capacity(THREAD_BUF_FLUSH_BYTES + 256)));
        sink.register_thread_buffer(&buf);
        self.buffers.push(ThreadBuffer {
            sink_id: sink.id,
            writer: Arc::clone(&sink.writer),
            buf,
        });
        let idx = self.buffers.len() - 1;
        self.last_sink_id = sink.id;
        self.last_buf_idx = idx;
        &self.buffers[idx]
    }

    fn lookup_custom_label_slot(
        &mut self,
        sink_id: u64,
        labels: &LabelTable,
        task_id: u64,
    ) -> usize {
        if self.label_cache.is_empty() {
            self.label_cache = (0..TLS_LABEL_CACHE_SLOTS)
                .map(|_| LabelCacheSlot::empty())
                .collect();
        }
        // Load version BEFORE reading the shard on a miss so concurrent
        // `register_label` updates cannot be cached under a newer version.
        let version = labels.label_version.load(Ordering::Acquire);
        let slot_idx = (task_id as usize) & (TLS_LABEL_CACHE_SLOTS - 1);
        let slot = &mut self.label_cache[slot_idx];
        if slot.sink_id != sink_id || slot.task_id != task_id || slot.version != version {
            slot.sink_id = sink_id;
            slot.version = version;
            slot.task_id = task_id;
            slot.label = labels.get_custom_label(task_id);
        }
        slot_idx
    }

    fn evict_label(&mut self, sink_id: u64, task_id: u64) {
        if !self.label_cache.is_empty() {
            let slot_idx = (task_id as usize) & (TLS_LABEL_CACHE_SLOTS - 1);
            let slot = &mut self.label_cache[slot_idx];
            if slot.sink_id == sink_id && slot.task_id == task_id {
                slot.task_id = 0;
                slot.label = None;
            }
        }
    }
}

#[cfg(tokio_unstable)]
thread_local! {
    static CACHED_OS_TID: Cell<u64> = const { Cell::new(u64::MAX) };
    static ACTIVE_POLLS: RefCell<Vec<u128>> = const { RefCell::new(Vec::new()) };
    static TLS_STATE: RefCell<ThreadLocalState> = const { RefCell::new(ThreadLocalState::new()) };
}

#[cfg(tokio_unstable)]
#[inline]
fn unix_ns_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(tokio_unstable)]
fn current_os_tid_uncached() -> u64 {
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
#[inline]
fn current_os_tid() -> u64 {
    CACHED_OS_TID.with(|cell| {
        let cached = cell.get();
        if cached != u64::MAX {
            cached
        } else {
            let tid = current_os_tid_uncached();
            cell.set(tid);
            tid
        }
    })
}

#[cfg(tokio_unstable)]
struct TaskIdBuf {
    bytes: [u8; 20],
    len: usize,
    value: u64,
    valid: bool,
}

#[cfg(tokio_unstable)]
impl TaskIdBuf {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        if self.valid && self.len > 0 {
            &self.bytes[..self.len]
        } else {
            b"0"
        }
    }

    #[inline]
    fn as_u64(&self) -> u64 {
        if self.valid { self.value } else { 0 }
    }
}

#[cfg(tokio_unstable)]
impl std::fmt::Write for TaskIdBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let src = s.as_bytes();
        let end = self.len.checked_add(src.len()).ok_or(std::fmt::Error)?;
        if end > self.bytes.len() {
            self.valid = false;
            return Err(std::fmt::Error);
        }
        for &b in src {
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
        }
        self.bytes[self.len..end].copy_from_slice(src);
        self.len = end;
        Ok(())
    }
}

#[cfg(tokio_unstable)]
#[inline]
fn capture_task_id(id: tokio::task::Id) -> TaskIdBuf {
    use std::fmt::Write as _;
    let mut buf = TaskIdBuf {
        bytes: [0; 20],
        len: 0,
        value: 0,
        valid: true,
    };
    if write!(buf, "{id}").is_err() {
        buf.valid = false;
    }
    buf
}

#[cfg(all(tokio_unstable, test))]
fn task_id_u64(id: tokio::task::Id) -> u64 {
    capture_task_id(id).as_u64()
}

#[cfg(tokio_unstable)]
#[inline]
fn push_u32(buf: &mut Vec<u8>, mut val: u32) {
    let mut tmp = [0u8; 10];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (val % 10) as u8;
        val /= 10;
        if val == 0 {
            break;
        }
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[cfg(tokio_unstable)]
const DEC_DIGITS_LUT: &[u8; 200] = b"\
    0001020304050607080910111213141516171819\
    2021222324252627282930313233343536373839\
    4041424344454647484950515253545556575859\
    6061626364656667686970717273747576777879\
    8081828384858687888990919293949596979899";

#[cfg(tokio_unstable)]
#[inline]
fn push_u64(buf: &mut Vec<u8>, mut val: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    while val >= 100 {
        let rem = ((val % 100) as usize) * 2;
        val /= 100;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[rem];
        tmp[i + 1] = DEC_DIGITS_LUT[rem + 1];
    }
    if val >= 10 {
        let rem = (val as usize) * 2;
        i -= 2;
        tmp[i] = DEC_DIGITS_LUT[rem];
        tmp[i + 1] = DEC_DIGITS_LUT[rem + 1];
    } else {
        i -= 1;
        tmp[i] = b'0' + val as u8;
    }
    buf.extend_from_slice(&tmp[i..]);
}

#[cfg(tokio_unstable)]
#[inline]
fn push_u128(buf: &mut Vec<u8>, mut val: u128) {
    if let Ok(v64) = u64::try_from(val) {
        push_u64(buf, v64);
        return;
    }
    let mut tmp = [0u8; 39];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (val % 10) as u8;
        val /= 10;
        if val == 0 {
            break;
        }
    }
    buf.extend_from_slice(&tmp[i..]);
}

fn push_json_escaped(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if !bytes.iter().any(|&b| b < 0x20 || b == b'"' || b == b'\\') {
        buf.extend_from_slice(bytes);
        return;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'\\' => b"\\\\",
            b'"' => b"\\\"",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0..=0x1f => {
                buf.extend_from_slice(&bytes[start..i]);
                buf.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(b >> 4) as usize],
                    HEX[(b & 0x0f) as usize],
                ]);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        buf.extend_from_slice(&bytes[start..i]);
        buf.extend_from_slice(esc);
        start = i + 1;
    }
    buf.extend_from_slice(&bytes[start..]);
}

fn escape_json_str(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    push_json_escaped(&mut out, s);
    String::from_utf8(out).expect("JSON-escaping valid UTF-8 always produces valid UTF-8")
}

#[cfg(tokio_unstable)]
#[inline]
fn push_location_escaped(buf: &mut Vec<u8>, loc: &std::panic::Location<'_>) {
    push_json_escaped(buf, loc.file());
    buf.push(b':');
    push_u32(buf, loc.line());
    buf.push(b':');
    push_u32(buf, loc.column());
}

#[cfg(tokio_unstable)]
#[inline]
fn maybe_flush_thread_buf(tb: &ThreadBuffer, buf: &mut Vec<u8>) {
    if buf.len() >= THREAD_BUF_FLUSH_BYTES {
        if let Ok(mut writer) = tb.writer.lock() {
            let _ = writer.write_all(buf);
        }
        buf.clear();
        if buf.capacity() > THREAD_BUF_MAX_RETAINED_BYTES {
            buf.shrink_to(THREAD_BUF_FLUSH_BYTES + 256);
        }
    }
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
            sink: Arc::new(SharedSink::new(file)),
            labels: Arc::new(LabelTable::new()),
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
        self.labels.register_label(task_id, label);
    }

    /// Flushes buffered interval and lifecycle records to disk.
    ///
    /// Call this explicitly during shutdown when storing the recorder in a
    /// `static OnceLock<TaskStitchRecorder>`, because `Drop` does not run on process exit.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if a lock is poisoned or flushing fails.
    pub fn flush(&self) -> io::Result<()> {
        self.sink.flush_all()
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
        let spawn_sink = emit_lifecycle.then(|| Arc::clone(&self.sink));
        let terminate_labels = Arc::clone(&self.labels);
        let terminate_sink_id = self.sink.id;
        let terminate_sink = emit_lifecycle.then(|| Arc::clone(&self.sink));
        let after_labels = Arc::clone(&self.labels);
        let after_sink = Arc::clone(&self.sink);

        builder
            .on_task_spawn(move |meta| {
                let id_buf = capture_task_id(meta.id());
                let id = id_buf.as_u64();
                spawn_labels.on_spawn(id);
                if let Some(sink) = &spawn_sink {
                    let tid = current_os_tid();
                    let ts_ns = unix_ns_now();
                    let loc = meta.spawned_at();
                    TLS_STATE.with(|cell| {
                        let mut state = cell.borrow_mut();
                        let tb = state.buffer_for(sink);
                        if let Ok(mut buf) = tb.buf.lock() {
                            buf.extend_from_slice(b"{\"kind\":\"spawn\",\"tid\":");
                            push_u64(&mut buf, tid);
                            buf.extend_from_slice(b",\"ts_ns\":");
                            push_u128(&mut buf, ts_ns);
                            buf.extend_from_slice(b",\"task_id\":");
                            buf.extend_from_slice(id_buf.as_bytes());
                            buf.extend_from_slice(b",\"label\":\"");
                            push_location_escaped(&mut buf, loc);
                            buf.extend_from_slice(b"\"}\n");
                            maybe_flush_thread_buf(tb, &mut buf);
                        }
                    });
                }
            })
            .on_task_terminate(move |meta| {
                let id_buf = capture_task_id(meta.id());
                let id = id_buf.as_u64();
                terminate_labels.on_terminate(id);
                TLS_STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    state.evict_label(terminate_sink_id, id);
                    if let Some(sink) = &terminate_sink {
                        let tid = current_os_tid();
                        let ts_ns = unix_ns_now();
                        let tb = state.buffer_for(sink);
                        if let Ok(mut buf) = tb.buf.lock() {
                            buf.extend_from_slice(b"{\"kind\":\"terminate\",\"tid\":");
                            push_u64(&mut buf, tid);
                            buf.extend_from_slice(b",\"ts_ns\":");
                            push_u128(&mut buf, ts_ns);
                            buf.extend_from_slice(b",\"task_id\":");
                            buf.extend_from_slice(id_buf.as_bytes());
                            buf.extend_from_slice(b"}\n");
                            maybe_flush_thread_buf(tb, &mut buf);
                        }
                    }
                });
            })
            .on_before_task_poll(move |_meta| {
                let start_ns = unix_ns_now();
                ACTIVE_POLLS.with(|stack| stack.borrow_mut().push(start_ns));
            })
            .on_after_task_poll(move |meta| {
                let end_ns = unix_ns_now();
                let Some(start_ns) = ACTIVE_POLLS.with(|stack| stack.borrow_mut().pop()) else {
                    return;
                };
                if end_ns < start_ns {
                    return;
                }
                let id_buf = capture_task_id(meta.id());
                let has_custom = after_labels.custom_label_count.load(Ordering::Acquire) != 0;
                TLS_STATE.with(|cell| {
                    let state = &mut *cell.borrow_mut();
                    state.ensure_tid_prefix();
                    let buf_idx = {
                        let _ = state.buffer_for(&after_sink);
                        state.last_buf_idx
                    };
                    let custom_slot = if has_custom {
                        Some(state.lookup_custom_label_slot(
                            after_sink.id,
                            &after_labels,
                            id_buf.as_u64(),
                        ))
                    } else {
                        None
                    };
                    let tb = &state.buffers[buf_idx];
                    if let Ok(mut buf) = tb.buf.lock() {
                        buf.extend_from_slice(&state.tid_poll_prefix);
                        push_u128(&mut buf, start_ns);
                        buf.extend_from_slice(b",\"end_ns\":");
                        push_u128(&mut buf, end_ns);
                        buf.extend_from_slice(b",\"task_id\":");
                        buf.extend_from_slice(id_buf.as_bytes());
                        buf.extend_from_slice(b",\"label\":\"");
                        if let Some(escaped) =
                            custom_slot.and_then(|idx| state.label_cache[idx].label.as_deref())
                        {
                            buf.extend_from_slice(escaped.as_bytes());
                        } else {
                            push_location_escaped(&mut buf, meta.spawned_at());
                        }
                        buf.extend_from_slice(b"\"}\n");
                        maybe_flush_thread_buf(tb, &mut buf);
                    }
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
            let _guard = clone.sink.writer.lock().expect("lock writer");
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
            assert!(recorder.labels.is_empty());
            assert_eq!(
                recorder.labels.custom_label_count.load(Ordering::Acquire),
                0
            );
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

    #[cfg(tokio_unstable)]
    #[test]
    fn flushes_thread_local_buffers_before_runtime_drop_and_refreshes_labels() {
        let dir = unique_temp_dir("flush-live");
        let log_path = dir.join("stitch.jsonl");
        let recorder = TaskStitchRecorder::to_path(&log_path).expect("create recorder");
        let mut builder = tokio::runtime::Builder::new_current_thread();
        recorder.install(&mut builder);
        let rt = builder.build().expect("build runtime");
        let rec_in_task = recorder.clone();
        rt.block_on(async move {
            let task = tokio::spawn(async move {
                // Poll 1 uses default location label; yield so label update takes effect on poll 2.
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
            });
            let id = task_id_u64(task.id());
            tokio::task::yield_now().await;
            rec_in_task.register_label(id, "phase_one");
            tokio::task::yield_now().await;
            rec_in_task.register_label(id, "phase_two");
            task.await.expect("spawned task");
            // Flush while runtime is still alive.
            rec_in_task.flush().expect("live flush");
            let contents = std::fs::read_to_string(&log_path).expect("read stitch log");
            assert!(
                contents.contains("\"label\":\"phase_one\"")
                    || contents.contains("\"label\":\"phase_two\""),
                "expected refreshed label in flushed output: {contents}"
            );
            assert!(
                contents.lines().count() >= 3,
                "expected buffered polls flushed before runtime drop: {contents}"
            );
        });
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
