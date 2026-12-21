//! Opt-in Tokio runtime hook crate that records `(os_tid, start_unix_ns, end_unix_ns, task_id, label)`
//! poll intervals (and optional task lifecycle events) in a compact append-only little-endian binary
//! stream (`HSTL` v1) to `HOTLAP_STITCH_LOG`. Hot Lap reads the stream to stitch Tokio tasks
//! directly inside OS worker-thread flamegraph stacks (`xctrace` on macOS) and summarize per-poll
//! latency tails without `console-subscriber` gRPC overhead.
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
use std::time::Instant;
use std::time::{SystemTime, UNIX_EPOCH};

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";

const HSTL_MAGIC: &[u8; 4] = b"HSTL";
const HSTL_VERSION: u8 = 1;
const HSTL_HEADER_LEN: usize = 24;

const TAG_LABEL_DEF: u8 = 1;
#[cfg(tokio_unstable)]
const TAG_POLL_COMPACT: u8 = 2;
#[cfg(tokio_unstable)]
const TAG_POLL_WIDE: u8 = 3;
#[cfg(tokio_unstable)]
const TAG_SPAWN: u8 = 4;
#[cfg(tokio_unstable)]
const TAG_TID_DEF: u8 = 5;
#[cfg(tokio_unstable)]
const TAG_TERMINATE: u8 = 6;

const LABEL_SHARDS: usize = 16;
#[cfg(tokio_unstable)]
const TLS_LABEL_CACHE_SLOTS: usize = 64;
#[cfg(tokio_unstable)]
const TLS_LOC_CACHE_SLOTS: usize = 64;
#[cfg(tokio_unstable)]
const TLS_TASK_ID_CACHE_SLOTS: usize = 64;
#[cfg(tokio_unstable)]
const THREAD_BUF_FLUSH_BYTES: usize = 16 * 1024;
#[cfg(tokio_unstable)]
const THREAD_BUF_MAX_RETAINED_BYTES: usize = 64 * 1024;

static NEXT_SINK_ID: AtomicU64 = AtomicU64::new(1);

struct BinaryRegistry {
    labels: HashMap<Box<str>, u32>,
    next_label_id: u32,
    #[cfg(tokio_unstable)]
    tids: HashMap<u64, u16>,
    #[cfg(tokio_unstable)]
    next_tid_idx: u16,
}

impl BinaryRegistry {
    fn new() -> Self {
        Self {
            labels: HashMap::new(),
            next_label_id: 0,
            #[cfg(tokio_unstable)]
            tids: HashMap::new(),
            #[cfg(tokio_unstable)]
            next_tid_idx: 0,
        }
    }
}

struct SharedSink {
    #[cfg_attr(not(tokio_unstable), allow(dead_code))]
    id: u64,
    #[cfg(tokio_unstable)]
    base_unix_ns: u128,
    #[cfg(tokio_unstable)]
    base_instant: Instant,
    registry: Mutex<BinaryRegistry>,
    writer: Arc<Mutex<BufWriter<File>>>,
    thread_buffers: Mutex<Vec<Weak<Mutex<Vec<u8>>>>>,
}

impl SharedSink {
    fn new(mut file: File) -> io::Result<Self> {
        let base_unix_ns = unix_ns_now();
        #[cfg(tokio_unstable)]
        let base_instant = Instant::now();

        let mut header = [0_u8; HSTL_HEADER_LEN];
        header[0..4].copy_from_slice(HSTL_MAGIC);
        header[4] = HSTL_VERSION;
        header[8..24].copy_from_slice(&base_unix_ns.to_le_bytes());
        file.write_all(&header)?;

        Ok(Self {
            id: NEXT_SINK_ID.fetch_add(1, Ordering::Relaxed),
            #[cfg(tokio_unstable)]
            base_unix_ns,
            #[cfg(tokio_unstable)]
            base_instant,
            registry: Mutex::new(BinaryRegistry::new()),
            writer: Arc::new(Mutex::new(BufWriter::with_capacity(64 * 1024, file))),
            thread_buffers: Mutex::new(Vec::new()),
        })
    }

    #[cfg(tokio_unstable)]
    #[inline]
    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.base_instant.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    #[cfg(tokio_unstable)]
    #[inline]
    fn now_unix_ns(&self) -> u128 {
        self.base_unix_ns
            .saturating_add(u128::from(self.elapsed_ns()))
    }

    /// Interns `label` into the binary stream, writing `TAG_LABEL_DEF` directly to `self.writer`
    /// while holding `self.registry` so no thread can flush a record referencing `label_id`
    /// before its definition appears in the file.
    fn intern_label(&self, label: &str) -> Option<u32> {
        let clamped = clamp_utf8_len(label, usize::from(u16::MAX));
        let mut reg = self.registry.lock().ok()?;
        if let Some(&id) = reg.labels.get(clamped) {
            return Some(id);
        }
        if reg.next_label_id == u32::MAX {
            return None;
        }
        let id = reg.next_label_id;
        let len_u16 = u16::try_from(clamped.len()).ok()?;
        let mut hdr = [0_u8; 7];
        hdr[0] = TAG_LABEL_DEF;
        hdr[1..5].copy_from_slice(&id.to_le_bytes());
        hdr[5..7].copy_from_slice(&len_u16.to_le_bytes());
        {
            let mut writer = self.writer.lock().ok()?;
            writer.write_all(&hdr).ok()?;
            writer.write_all(clamped.as_bytes()).ok()?;
        }
        reg.next_label_id += 1;
        reg.labels.insert(Box::from(clamped), id);
        Some(id)
    }

    /// Interns an OS thread ID into a compact `u16` index, emitting `TAG_TID_DEF` directly to
    /// `self.writer` while holding `self.registry`. Returns `u16::MAX` if the 65,535-thread table
    /// is exhausted (callers fall back to `TAG_POLL_WIDE`).
    #[cfg(tokio_unstable)]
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
                return u16::MAX;
            }
        }
        reg.next_tid_idx += 1;
        reg.tids.insert(tid, idx);
        idx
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

    #[cfg(tokio_unstable)]
    fn get_custom_label(&self, task_id: u64) -> Option<u32> {
        self.shard_for(task_id)
            .lock()
            .ok()
            .and_then(|guard| guard.get(&task_id).copied().flatten())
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
    tid: u64,
    tid_idx: u16,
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
#[derive(Clone, Copy)]
struct LabelCacheSlot {
    sink_id: u64,
    version: u64,
    task_id: u64,
    label_id: Option<u32>,
}

#[cfg(tokio_unstable)]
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

#[cfg(tokio_unstable)]
#[derive(Clone, Copy)]
struct LocCacheSlot {
    sink_id: u64,
    loc_ptr: usize,
    label_id: u32,
}

#[cfg(tokio_unstable)]
impl LocCacheSlot {
    const fn empty() -> Self {
        Self {
            sink_id: 0,
            loc_ptr: 0,
            label_id: 0,
        }
    }
}

#[cfg(tokio_unstable)]
struct ActivePollStack {
    top: Cell<u64>,
    depth: Cell<u32>,
    overflow: RefCell<Vec<u64>>,
}

#[cfg(tokio_unstable)]
impl ActivePollStack {
    const fn new() -> Self {
        Self {
            top: Cell::new(0),
            depth: Cell::new(0),
            overflow: RefCell::new(Vec::new()),
        }
    }

    #[inline]
    fn push(&self, start_ns: u64) {
        let depth = self.depth.get();
        if depth == 0 {
            self.top.set(start_ns);
            self.depth.set(1);
        } else {
            self.overflow.borrow_mut().push(start_ns);
            self.depth.set(depth + 1);
        }
    }

    #[inline]
    fn pop(&self) -> Option<u64> {
        let depth = self.depth.get();
        if depth == 0 {
            return None;
        }
        if depth == 1 {
            self.depth.set(0);
            Some(self.top.get())
        } else {
            self.depth.set(depth - 1);
            self.overflow.borrow_mut().pop()
        }
    }
}

#[cfg(tokio_unstable)]
#[derive(Clone, Copy)]
struct TaskIdCacheSlot {
    id: Option<tokio::task::Id>,
    value: u64,
}

#[cfg(tokio_unstable)]
impl TaskIdCacheSlot {
    const fn empty() -> Self {
        Self { id: None, value: 0 }
    }
}

#[cfg(tokio_unstable)]
struct QuickHasher(u64);

#[cfg(tokio_unstable)]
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

#[cfg(tokio_unstable)]
struct ThreadLocalState {
    buffers: Vec<ThreadBuffer>,
    last_sink_id: u64,
    last_buf_idx: usize,
    label_cache: [LabelCacheSlot; TLS_LABEL_CACHE_SLOTS],
    loc_cache: [LocCacheSlot; TLS_LOC_CACHE_SLOTS],
    task_id_cache: [TaskIdCacheSlot; TLS_TASK_ID_CACHE_SLOTS],
    loc_scratch: String,
}

#[cfg(tokio_unstable)]
impl ThreadLocalState {
    const fn new() -> Self {
        Self {
            buffers: Vec::new(),
            last_sink_id: 0,
            last_buf_idx: 0,
            label_cache: [LabelCacheSlot::empty(); TLS_LABEL_CACHE_SLOTS],
            loc_cache: [LocCacheSlot::empty(); TLS_LOC_CACHE_SLOTS],
            task_id_cache: [TaskIdCacheSlot::empty(); TLS_TASK_ID_CACHE_SLOTS],
            loc_scratch: String::new(),
        }
    }

    #[inline]
    fn resolve_task_id(&mut self, id: tokio::task::Id) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = QuickHasher(0);
        id.hash(&mut h);
        let slot_idx = (h.finish() as usize) & (TLS_TASK_ID_CACHE_SLOTS - 1);
        let slot = &mut self.task_id_cache[slot_idx];
        if slot.id == Some(id) {
            return slot.value;
        }
        let value = task_id_u64(id);
        slot.id = Some(id);
        slot.value = value;
        value
    }

    fn buffer_idx_for(&mut self, sink: &Arc<SharedSink>) -> usize {
        if self.last_sink_id == sink.id && self.last_buf_idx < self.buffers.len() {
            return self.last_buf_idx;
        }
        // Reclaim buffers whose recorder and runtime hooks have both been dropped.
        self.buffers.retain(|tb| Arc::strong_count(&tb.writer) > 1);
        if let Some(idx) = self.buffers.iter().position(|tb| tb.sink_id == sink.id) {
            self.last_sink_id = sink.id;
            self.last_buf_idx = idx;
            return idx;
        }
        let tid = current_os_tid();
        let tid_idx = sink.register_tid(tid);
        let buf = Arc::new(Mutex::new(Vec::with_capacity(THREAD_BUF_FLUSH_BYTES + 256)));
        sink.register_thread_buffer(&buf);
        self.buffers.push(ThreadBuffer {
            sink_id: sink.id,
            tid,
            tid_idx,
            writer: Arc::clone(&sink.writer),
            buf,
        });
        let idx = self.buffers.len() - 1;
        self.last_sink_id = sink.id;
        self.last_buf_idx = idx;
        idx
    }

    #[inline]
    fn lookup_custom_label(
        &mut self,
        sink_id: u64,
        labels: &LabelTable,
        task_id: u64,
    ) -> Option<u32> {
        // Load version BEFORE reading the shard on a miss so concurrent
        // `register_label` updates cannot be cached under a newer version.
        let version = labels.label_version.load(Ordering::Acquire);
        let slot_idx = (task_id as usize) & (TLS_LABEL_CACHE_SLOTS - 1);
        let slot = &mut self.label_cache[slot_idx];
        if slot.sink_id != sink_id || slot.task_id != task_id || slot.version != version {
            slot.sink_id = sink_id;
            slot.version = version;
            slot.task_id = task_id;
            slot.label_id = labels.get_custom_label(task_id);
        }
        slot.label_id
    }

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
        self.loc_scratch.clear();
        use std::fmt::Write as _;
        let _ = write!(
            self.loc_scratch,
            "{}:{}:{}",
            loc.file(),
            loc.line(),
            loc.column()
        );
        let label_id = sink.intern_label(&self.loc_scratch)?;
        slot.sink_id = sink.id;
        slot.loc_ptr = loc_ptr;
        slot.label_id = label_id;
        Some(label_id)
    }

    fn evict_label(&mut self, sink_id: u64, task_id: u64) {
        let slot_idx = (task_id as usize) & (TLS_LABEL_CACHE_SLOTS - 1);
        let slot = &mut self.label_cache[slot_idx];
        if slot.sink_id == sink_id && slot.task_id == task_id {
            slot.task_id = 0;
            slot.label_id = None;
        }
    }
}

#[cfg(tokio_unstable)]
thread_local! {
    static CACHED_OS_TID: Cell<u64> = const { Cell::new(u64::MAX) };
    static ACTIVE_POLLS: ActivePollStack = const { ActivePollStack::new() };
    static TLS_STATE: RefCell<ThreadLocalState> = const { RefCell::new(ThreadLocalState::new()) };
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
struct TaskIdParser {
    value: u64,
    valid: bool,
    seen_digit: bool,
}

#[cfg(tokio_unstable)]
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

#[cfg(tokio_unstable)]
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

#[cfg(tokio_unstable)]
#[inline]
fn push_poll_record(
    buf: &mut Vec<u8>,
    tb: &ThreadBuffer,
    base_unix_ns: u128,
    start_delta_ns: u64,
    dur_ns: u64,
    task_id: u64,
    label_id: u32,
) {
    if tb.tid_idx != u16::MAX
        && dur_ns < u64::from(u32::MAX)
        && let Ok(task_id_u32) = u32::try_from(task_id)
    {
        let mut rec = [0_u8; 24];
        rec[0] = TAG_POLL_COMPACT;
        rec[2..4].copy_from_slice(&tb.tid_idx.to_le_bytes());
        rec[4..8].copy_from_slice(&label_id.to_le_bytes());
        rec[8..12].copy_from_slice(&(dur_ns as u32).to_le_bytes());
        rec[12..16].copy_from_slice(&task_id_u32.to_le_bytes());
        rec[16..24].copy_from_slice(&start_delta_ns.to_le_bytes());
        buf.extend_from_slice(&rec);
    } else {
        let start_ns = base_unix_ns.saturating_add(u128::from(start_delta_ns));
        let mut rec = [0_u8; 45];
        rec[0] = TAG_POLL_WIDE;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&tb.tid.to_le_bytes());
        rec[13..21].copy_from_slice(&task_id.to_le_bytes());
        rec[21..37].copy_from_slice(&start_ns.to_le_bytes());
        rec[37..45].copy_from_slice(&dur_ns.to_le_bytes());
        buf.extend_from_slice(&rec);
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

    /// Creates a stitch recorder writing binary `HSTL` v1 poll intervals to `path`.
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
            labels: Arc::new(LabelTable::new()),
            path,
            lifecycle_events: false,
        })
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
        let before_sink = Arc::clone(&self.sink);
        let after_labels = Arc::clone(&self.labels);
        let after_sink = Arc::clone(&self.sink);

        builder
            .on_task_spawn(move |meta| {
                let id = task_id_u64(meta.id());
                spawn_labels.on_spawn(id);
                if let Some(sink) = &spawn_sink {
                    let ts_ns = sink.now_unix_ns();
                    let loc = meta.spawned_at();
                    TLS_STATE.with(|cell| {
                        let state = &mut *cell.borrow_mut();
                        let Some(label_id) = state.resolve_location_label(sink, loc) else {
                            return;
                        };
                        let buf_idx = state.buffer_idx_for(sink);
                        let tb = &state.buffers[buf_idx];
                        if let Ok(mut buf) = tb.buf.lock() {
                            let mut rec = [0_u8; 37];
                            rec[0] = TAG_SPAWN;
                            rec[1..5].copy_from_slice(&label_id.to_le_bytes());
                            rec[5..13].copy_from_slice(&tb.tid.to_le_bytes());
                            rec[13..21].copy_from_slice(&id.to_le_bytes());
                            rec[21..37].copy_from_slice(&ts_ns.to_le_bytes());
                            buf.extend_from_slice(&rec);
                            maybe_flush_thread_buf(tb, &mut buf);
                        }
                    });
                }
            })
            .on_task_terminate(move |meta| {
                let id = task_id_u64(meta.id());
                terminate_labels.on_terminate(id);
                TLS_STATE.with(|cell| {
                    let state = &mut *cell.borrow_mut();
                    state.evict_label(terminate_sink_id, id);
                    if let Some(sink) = &terminate_sink {
                        let ts_ns = sink.now_unix_ns();
                        let buf_idx = state.buffer_idx_for(sink);
                        let tb = &state.buffers[buf_idx];
                        if let Ok(mut buf) = tb.buf.lock() {
                            let mut rec = [0_u8; 33];
                            rec[0] = TAG_TERMINATE;
                            rec[1..9].copy_from_slice(&tb.tid.to_le_bytes());
                            rec[9..17].copy_from_slice(&id.to_le_bytes());
                            rec[17..33].copy_from_slice(&ts_ns.to_le_bytes());
                            buf.extend_from_slice(&rec);
                            maybe_flush_thread_buf(tb, &mut buf);
                        }
                    }
                });
            })
            .on_before_task_poll(move |_meta| {
                let start_delta_ns = before_sink.elapsed_ns();
                ACTIVE_POLLS.with(|stack| stack.push(start_delta_ns));
            })
            .on_after_task_poll(move |meta| {
                let end_delta_ns = after_sink.elapsed_ns();
                let Some(start_delta_ns) = ACTIVE_POLLS.with(ActivePollStack::pop) else {
                    return;
                };
                let dur_ns = end_delta_ns.saturating_sub(start_delta_ns);
                let raw_id = meta.id();
                let has_custom = after_labels.custom_label_count.load(Ordering::Acquire) != 0;
                TLS_STATE.with(|cell| {
                    let state = &mut *cell.borrow_mut();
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
                    let buf_idx = state.buffer_idx_for(&after_sink);
                    let tb = &state.buffers[buf_idx];
                    if let Ok(mut buf) = tb.buf.lock() {
                        push_poll_record(
                            &mut buf,
                            tb,
                            after_sink.base_unix_ns,
                            start_delta_ns,
                            dur_ns,
                            task_id,
                            label_id,
                        );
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

    #[cfg(tokio_unstable)]
    #[derive(Default)]
    struct DecodedStream {
        labels: Vec<String>,
        tids: Vec<u64>,
        polls: Vec<(u64, u128, u64, u64, String)>,
        spawns: usize,
        terminates: usize,
    }

    #[cfg(tokio_unstable)]
    fn decode_hstl(bytes: &[u8]) -> DecodedStream {
        assert!(bytes.len() >= HSTL_HEADER_LEN, "short HSTL header");
        assert_eq!(&bytes[0..4], HSTL_MAGIC);
        assert_eq!(bytes[4], HSTL_VERSION);
        let base_unix_ns = u128::from_le_bytes(bytes[8..24].try_into().unwrap());
        let mut out = DecodedStream::default();
        let mut pos = HSTL_HEADER_LEN;
        while pos < bytes.len() {
            match bytes[pos] {
                TAG_LABEL_DEF => {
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
                TAG_POLL_COMPACT => {
                    let tid_idx = u16::from_le_bytes(bytes[pos + 2..pos + 4].try_into().unwrap());
                    let label_id = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
                    let dur_ns = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().unwrap());
                    let task_id = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
                    let delta = u64::from_le_bytes(bytes[pos + 16..pos + 24].try_into().unwrap());
                    out.polls.push((
                        out.tids[usize::from(tid_idx)],
                        base_unix_ns + u128::from(delta),
                        u64::from(dur_ns),
                        u64::from(task_id),
                        out.labels[label_id as usize].clone(),
                    ));
                    pos += 24;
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
                TAG_SPAWN => {
                    let label_id = u32::from_le_bytes(bytes[pos + 1..pos + 5].try_into().unwrap());
                    assert!((label_id as usize) < out.labels.len());
                    out.spawns += 1;
                    pos += 37;
                }
                TAG_TERMINATE => {
                    out.terminates += 1;
                    pos += 33;
                }
                other => panic!("unexpected tag {other} at offset {pos}"),
            }
        }
        out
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
    fn flush_returns_error_when_writer_lock_is_poisoned() {
        let dir = unique_temp_dir("poison");
        let log_path = dir.join("stitch.hstl");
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
        let decoded = decode_hstl(&bytes);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(tokio_unstable)]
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
        let bytes = std::fs::read(&log_path).expect("read stitch log");
        let decoded = decode_hstl(&bytes);
        assert_eq!(decoded.spawns, 1, "expected exactly 1 spawned task");
        assert_eq!(decoded.terminates, 1, "expected exactly 1 terminate");
        assert!(decoded.polls.len() >= 2, "expected yield_now polls");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(tokio_unstable)]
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
            let bytes = std::fs::read(&log_path).expect("read stitch log");
            let decoded = decode_hstl(&bytes);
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
}
