use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::fs::File;
use std::hash::BuildHasher as _;
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::path::Path;

use hashbrown::HashTable;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";
pub const STITCH_LOG_FILE: &str = "profile.raw.task-stitch.hstl";
pub const STACKS_STITCHED_FOLDED: &str = "stacks.stitched.folded";
pub const DEFAULT_LONG_POLL_THRESHOLDS_NS: [u64; 3] = [
    1_000_000,  // 1 ms
    5_000_000,  // 5 ms
    10_000_000, // 10 ms
];

const STREAM_BUF_CAPACITY: usize = 64 * 1024;
const BINARY_READ_BUF_CAPACITY: usize = 64 * 1024;
const MAX_SNAPSHOT_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

const HSTL_MAGIC: &[u8; 4] = b"HSTL";
const HSTL_V1_VERSION: u8 = 1;
const HSTL_V2_VERSION: u8 = 2;
const HSTL_V1_HEADER_LEN: usize = 24;
const HSTL_V2_HEADER_LEN: usize = 32;

const HSTL_FLAG_INSTRUMENTED_FUTURES: u8 = 1 << 0;
const HSTL_FLAG_TRACING_SPANS: u8 = 1 << 1;
const HSTL_FLAG_RUNTIME_HOOKS: u8 = 1 << 2;
const HSTL_FLAG_RAYON_JOBS: u8 = 1 << 3;
const HSTL_KNOWN_FLAGS: u8 = HSTL_FLAG_INSTRUMENTED_FUTURES
    | HSTL_FLAG_TRACING_SPANS
    | HSTL_FLAG_RUNTIME_HOOKS
    | HSTL_FLAG_RAYON_JOBS;

const TAG_LABEL_DEF: u8 = 1;
const TAG_POLL_COMPACT: u8 = 2;
const TAG_POLL_WIDE: u8 = 3;
const TAG_SPAWN: u8 = 4;
const TAG_TID_DEF: u8 = 5;
const TAG_TERMINATE: u8 = 6;
const TAG_POLL_CHUNK_16: u8 = 7;
const TAG_SUMMARY_SNAPSHOT: u8 = 8;
const TAG_RAYON_LABEL_DEF: u8 = 9;

const DURATION_OVERFLOW_BIT: u32 = 1_u32 << 31;
const MAX_BLOCK_POLLS: u16 = 4_096;
const MAX_PARALLELISM_SWEEP_INTERVALS: usize = 65_536;

/// Exact-mode cap before spilling a [`DurationSketch`] into a fixed-size log-linear histogram.
const EXACT_SPILL_THRESHOLD: usize = 512;
/// Exact single-nanosecond buckets (`0..32` ns) at the bottom of the log-linear histogram.
const LOG_HIST_LINEAR: usize = 32;
/// Sub-buckets per power-of-two octave (`<= 3.125%` bucket width, `<= 1.56%` midpoint error).
const LOG_HIST_SUB_BUCKETS: usize = 32;
const LOG_HIST_MIN_EXP: u32 = 5; // 2^5 = 32 ns
const LOG_HIST_MAX_EXP: u32 = 44; // covers up to 2^45 - 1 ns (~9.77 hours)
/// `32 + 40 * 32 + 1 = 1_313` `u32` counters (~5.1 KiB fixed heap footprint).
const LOG_HIST_BUCKETS: usize = LOG_HIST_LINEAR
    + ((LOG_HIST_MAX_EXP - LOG_HIST_MIN_EXP + 1) as usize) * LOG_HIST_SUB_BUCKETS
    + 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPollInterval {
    pub tid: u64,
    pub start_ns: u128,
    pub end_ns: u128,
    pub task_id: u64,
    pub label: String,
}

/// Borrowed view of an indexed [`TaskPollInterval`] returned by [`TaskStitchIndex::find`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskPollIntervalRef<'a> {
    pub tid: u64,
    pub start_ns: u128,
    pub end_ns: u128,
    pub task_id: u64,
    pub label: &'a str,
}

impl TaskPollIntervalRef<'_> {
    /// Materializes an owned [`TaskPollInterval`].
    #[must_use]
    pub fn to_owned_interval(&self) -> TaskPollInterval {
        TaskPollInterval {
            tid: self.tid,
            start_ns: self.start_ns,
            end_ns: self.end_ns,
            task_id: self.task_id,
            label: self.label.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TaskStitchLifecycleEvent {
    Spawn {
        tid: u64,
        ts_ns: u128,
        task_id: u64,
        label: String,
    },
    Terminate {
        tid: u64,
        ts_ns: u128,
        task_id: u64,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PollDurationStats {
    pub count: usize,
    pub total_busy_ns: u128,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub p99_9_ns: u64,
    pub max_ns: u64,
    /// Number of polls with duration `>= threshold_ns`, keyed by threshold in nanoseconds.
    pub long_polls: BTreeMap<u64, usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPollSummary {
    pub task_id: u64,
    pub label: String,
    pub stats: PollDurationStats,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerBalanceSummary {
    pub tid: u64,
    pub poll_count: usize,
    pub total_busy_ns: u128,
    pub share_pct: f64,
}

#[allow(clippy::struct_excessive_bools)] // Independent stream status and provenance flags.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StitchLogSummary {
    pub overall: PollDurationStats,
    pub by_task: Vec<TaskPollSummary>,
    pub workers: Vec<WorkerBalanceSummary>,
    pub spawn_events: usize,
    pub terminate_events: usize,
    pub skipped_reversed_intervals: usize,
    pub truncated_tail_dropped: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub long_polls_estimated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_instrumented_futures: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_tracing_spans: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_runtime_hooks: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_rayon_jobs: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl StitchLogSummary {
    /// Renders a concise human-readable report of poll latency tails and worker balance.
    #[must_use]
    pub fn text(&self) -> String {
        self.text_with_limit(25)
    }

    /// Renders a concise human-readable report showing up to `task_limit` top tasks.
    #[must_use]
    pub fn text_with_limit(&self, task_limit: usize) -> String {
        let unit = if self.has_rayon_jobs {
            "segments"
        } else {
            "polls"
        };
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{unit}={} total_busy_ns={} p50_ns={} p95_ns={} p99_ns={} p99_9_ns={} max_ns={}",
            self.overall.count,
            self.overall.total_busy_ns,
            self.overall.p50_ns,
            self.overall.p95_ns,
            self.overall.p99_ns,
            self.overall.p99_9_ns,
            self.overall.max_ns
        );
        if !self.overall.long_polls.is_empty() {
            let parts = self
                .overall
                .long_polls
                .iter()
                .map(|(threshold, count)| format!(">={threshold}ns={count}"))
                .collect::<Vec<_>>()
                .join(" ");
            let estimate = if self.long_polls_estimated {
                " (estimated)"
            } else {
                ""
            };
            let _ = writeln!(out, "long_{unit}{estimate}: {parts}");
        }
        if self.spawn_events > 0 || self.terminate_events > 0 {
            let _ = writeln!(
                out,
                "lifecycle: spawns={} terminates={}",
                self.spawn_events, self.terminate_events
            );
        }
        if !self.workers.is_empty() {
            out.push_str("\nWorkers\n");
            for worker in &self.workers {
                let _ = writeln!(
                    out,
                    "tid {:>6} {unit}={:>6} busy_ns={} share={:.1}%",
                    worker.tid, worker.poll_count, worker.total_busy_ns, worker.share_pct
                );
            }
        }
        if !self.by_task.is_empty() && task_limit > 0 {
            out.push_str("\nTop tasks by busy duration\n");
            for task in self.by_task.iter().take(task_limit) {
                let _ = writeln!(
                    out,
                    "task {:>6} {unit}={:>6} busy_ns={} p50_ns={} p95_ns={} p99_ns={} max_ns={}  {}",
                    task.task_id,
                    task.stats.count,
                    task.stats.total_busy_ns,
                    task.stats.p50_ns,
                    task.stats.p95_ns,
                    task.stats.p99_ns,
                    task.stats.max_ns,
                    crate::folded::printable_field(&task.label),
                );
            }
        }
        if !self.warnings.is_empty() {
            out.push_str("\nWarnings\n");
            for warning in &self.warnings {
                let _ = writeln!(out, "- {}", crate::folded::printable_field(warning));
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StitchStats {
    pub intervals_loaded: usize,
    pub total_blocked_ns: u64,
    pub stitched_ns: u64,
    pub matched_samples: usize,
    #[serde(default)]
    pub truncated_tail_dropped: bool,
}

/// Block header anchoring up to `4,096` polls spanning `<= 4.29 s` so each [`CompactPoll`]
/// stores its start time in a plain `u32` offset (no wide-start sidecar required).
#[derive(Clone, Copy, Debug)]
struct PollBlock {
    base_start_ns: u128,
    first_idx: u32,
    len: u16,
}

/// Compact 16-byte representation of a poll interval indexed by OS thread.
///
/// - `start_offset_ns`: nanoseconds elapsed since the owning [`PollBlock::base_start_ns`].
/// - `duration_ns`: when bit 31 is clear, exact duration in nanoseconds (`< 2.147 s`); when bit 31
///   is set, the low 31 bits index into [`TaskStitchIndex::long_durations`].
/// - `task_idx`: index into [`TaskStitchIndex::task_ids`].
/// - `label_id`: index into [`TaskStitchIndex::labels`].
#[derive(Clone, Copy, Debug)]
struct CompactPoll {
    start_offset_ns: u32,
    duration_ns: u32,
    task_idx: u32,
    label_id: u32,
}

const _: () = assert!(std::mem::size_of::<CompactPoll>() == 16);

#[derive(Clone, Debug, Default)]
struct ThreadPolls {
    blocks: Vec<PollBlock>,
    polls: Vec<CompactPoll>,
    /// Sparse `(poll_idx, parent_idx)` links populated only when nested polls exist on this thread.
    nested_parents: Vec<(u32, u32)>,
}

impl ThreadPolls {
    #[inline]
    fn block_for_poll_idx(&self, poll_idx: u32) -> &PollBlock {
        let pos = self.blocks.partition_point(|b| b.first_idx <= poll_idx);
        &self.blocks[pos - 1]
    }

    #[inline]
    fn parent_of(&self, poll_idx: u32) -> Option<u32> {
        self.nested_parents
            .binary_search_by_key(&poll_idx, |&(idx, _)| idx)
            .ok()
            .map(|pos| self.nested_parents[pos].1)
    }
}

struct LabelInterner {
    labels: Vec<Box<str>>,
    table: HashTable<u32>,
    hasher: FxBuildHasher,
}

impl LabelInterner {
    fn new() -> Self {
        Self {
            labels: Vec::new(),
            table: HashTable::new(),
            hasher: FxBuildHasher,
        }
    }

    #[inline]
    fn intern(&mut self, label: &str) -> u32 {
        let hash = self.hasher.hash_one(label);
        if let Some(&id) = self
            .table
            .find(hash, |&id| &*self.labels[id as usize] == label)
        {
            return id;
        }
        let id =
            u32::try_from(self.labels.len()).expect("unique stitch label count exceeded u32::MAX");
        self.labels.push(Box::from(label));
        let labels = &self.labels;
        let hasher = &self.hasher;
        self.table.insert_unique(hash, id, |&existing| {
            hasher.hash_one(&*labels[existing as usize])
        });
        id
    }

    fn into_labels(self) -> Vec<Box<str>> {
        self.labels
    }
}

struct TaskIdInterner {
    task_ids: Vec<u64>,
    table: HashTable<u32>,
    hasher: FxBuildHasher,
    last_task_id: u64,
    last_task_idx: u32,
}

impl TaskIdInterner {
    fn new() -> Self {
        Self {
            task_ids: Vec::new(),
            table: HashTable::new(),
            hasher: FxBuildHasher,
            last_task_id: u64::MAX,
            last_task_idx: u32::MAX,
        }
    }

    #[inline]
    fn intern(&mut self, task_id: u64) -> u32 {
        if self.last_task_idx != u32::MAX && self.last_task_id == task_id {
            return self.last_task_idx;
        }
        let hash = self.hasher.hash_one(task_id);
        let idx = if let Some(&existing) = self
            .table
            .find(hash, |&idx| self.task_ids[idx as usize] == task_id)
        {
            existing
        } else {
            let idx = u32::try_from(self.task_ids.len())
                .expect("unique stitch task count exceeded u32::MAX");
            self.task_ids.push(task_id);
            let task_ids = &self.task_ids;
            let hasher = &self.hasher;
            self.table.insert_unique(hash, idx, |&existing| {
                hasher.hash_one(task_ids[existing as usize])
            });
            idx
        };
        self.last_task_id = task_id;
        self.last_task_idx = idx;
        idx
    }

    fn into_task_ids(self) -> Vec<u64> {
        self.task_ids
    }
}

type PollsByThread = FxHashMap<u64, ThreadPolls>;

#[derive(Clone, Debug, Default)]
pub struct TaskStitchIndex {
    by_tid: PollsByThread,
    labels: Vec<Box<str>>,
    task_ids: Vec<u64>,
    long_durations: Vec<u64>,
    intervals_loaded: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
    truncated_tail_dropped: bool,
    provenance_flags: u8,
    warnings: Vec<String>,
}

impl TaskStitchIndex {
    #[inline]
    fn poll_duration_ns(&self, iv: CompactPoll) -> u64 {
        if iv.duration_ns & DURATION_OVERFLOW_BIT == 0 {
            u64::from(iv.duration_ns)
        } else {
            self.long_durations[(iv.duration_ns & !DURATION_OVERFLOW_BIT) as usize]
        }
    }
}

/// Borrowed `Cow<'de, str>` deserializer that preserves zero-copy `&'de str` when unescaped.
struct BorrowedCowStr<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for BorrowedCowStr<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CowVisitor;

        impl<'de> Visitor<'de> for CowVisitor {
            type Value = BorrowedCowStr<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }

            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(BorrowedCowStr(Cow::Borrowed(v)))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(BorrowedCowStr(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(BorrowedCowStr(Cow::Owned(v)))
            }
        }

        deserializer.deserialize_str(CowVisitor)
    }
}

struct RawStitchRecord<'de> {
    kind: Option<Cow<'de, str>>,
    tid: Option<u64>,
    start_ns: Option<u128>,
    end_ns: Option<u128>,
    ts_ns: Option<u128>,
    task_id: Option<u64>,
    label: Option<Cow<'de, str>>,
}

impl<'de> Deserialize<'de> for RawStitchRecord<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        enum Field {
            Kind,
            Tid,
            StartNs,
            EndNs,
            TsNs,
            TaskId,
            Label,
            Ignore,
        }

        impl<'de> Deserialize<'de> for Field {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                struct FieldVisitor;

                impl Visitor<'_> for FieldVisitor {
                    type Value = Field;

                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("a task stitch JSON field name")
                    }

                    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                    where
                        E: de::Error,
                    {
                        Ok(match value {
                            "kind" => Field::Kind,
                            "tid" => Field::Tid,
                            "start_ns" => Field::StartNs,
                            "end_ns" => Field::EndNs,
                            "ts_ns" => Field::TsNs,
                            "task_id" => Field::TaskId,
                            "label" => Field::Label,
                            _ => Field::Ignore,
                        })
                    }
                }

                deserializer.deserialize_identifier(FieldVisitor)
            }
        }

        struct RecordVisitor;

        impl<'de> Visitor<'de> for RecordVisitor {
            type Value = RawStitchRecord<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a task stitch JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut kind = None;
                let mut tid = None;
                let mut start_ns = None;
                let mut end_ns = None;
                let mut ts_ns = None;
                let mut task_id = None;
                let mut label = None;

                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::Kind => {
                            kind = map
                                .next_value::<Option<BorrowedCowStr<'de>>>()?
                                .map(|s| s.0);
                        }
                        Field::Tid => tid = Some(map.next_value::<u64>()?),
                        Field::StartNs => start_ns = Some(map.next_value::<u128>()?),
                        Field::EndNs => end_ns = Some(map.next_value::<u128>()?),
                        Field::TsNs => ts_ns = Some(map.next_value::<u128>()?),
                        Field::TaskId => task_id = Some(map.next_value::<u64>()?),
                        Field::Label => {
                            label = map
                                .next_value::<Option<BorrowedCowStr<'de>>>()?
                                .map(|s| s.0);
                        }
                        Field::Ignore => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                Ok(RawStitchRecord {
                    kind,
                    tid,
                    start_ns,
                    end_ns,
                    ts_ns,
                    task_id,
                    label,
                })
            }
        }

        deserializer.deserialize_map(RecordVisitor)
    }
}

enum ParsedLine<'a> {
    Poll {
        tid: u64,
        start_ns: u128,
        end_ns: u128,
        task_id: u64,
        label: Cow<'a, str>,
    },
    Spawn {
        is_span: bool,
    },
    Terminate,
    ClockAnchor,
}

struct LineParseError {
    message: String,
    is_eof: bool,
}

#[inline]
fn parse_json_u64(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let &first = bytes.first()?;
    if !first.is_ascii_digit() {
        return None;
    }
    if first == b'0' {
        if bytes.get(1).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        return Some((0, &bytes[1..]));
    }
    let mut val = u64::from(first - b'0');
    let mut i = 1;
    while let Some(&b) = bytes.get(i) {
        if !b.is_ascii_digit() {
            break;
        }
        val = val.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
        i += 1;
    }
    Some((val, &bytes[i..]))
}

#[inline]
fn parse_json_u128(bytes: &[u8]) -> Option<(u128, &[u8])> {
    let &first = bytes.first()?;
    if !first.is_ascii_digit() {
        return None;
    }
    if first == b'0' {
        if bytes.get(1).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        return Some((0, &bytes[1..]));
    }
    let mut val64 = u64::from(first - b'0');
    let mut i = 1;
    while i < 19 {
        let Some(&b) = bytes.get(i) else {
            return Some((u128::from(val64), &bytes[i..]));
        };
        if !b.is_ascii_digit() {
            return Some((u128::from(val64), &bytes[i..]));
        }
        val64 = val64 * 10 + u64::from(b - b'0');
        i += 1;
    }
    let mut val = u128::from(val64);
    while let Some(&b) = bytes.get(i) {
        if !b.is_ascii_digit() {
            break;
        }
        val = val.checked_mul(10)?.checked_add(u128::from(b - b'0'))?;
        i += 1;
    }
    Some((val, &bytes[i..]))
}

/// Unescapes a canonical JSON string body (without surrounding quotes) into `out`.
/// Returns `false` for invalid escapes or UTF-16 surrogate pairs so callers fall back
/// to `serde_json` for full RFC 8259 handling and error reporting.
fn unescape_canonical_json_str(bytes: &[u8], out: &mut String) -> bool {
    out.clear();
    let mut i = 0;
    let mut chunk_start = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == b'"' {
            return false;
        }
        if b != b'\\' {
            i += 1;
            continue;
        }
        if i > chunk_start {
            let Ok(chunk) = std::str::from_utf8(&bytes[chunk_start..i]) else {
                return false;
            };
            out.push_str(chunk);
        }
        i += 1;
        let Some(&esc) = bytes.get(i) else {
            return false;
        };
        match esc {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000C}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let Some(hex) = bytes.get(i + 1..i + 5) else {
                    return false;
                };
                let mut code = 0_u32;
                for &h in hex {
                    let digit = match h {
                        b'0'..=b'9' => u32::from(h - b'0'),
                        b'a'..=b'f' => u32::from(h - b'a') + 10,
                        b'A'..=b'F' => u32::from(h - b'A') + 10,
                        _ => return false,
                    };
                    code = (code << 4) | digit;
                }
                let Some(ch) = char::from_u32(code) else {
                    return false;
                };
                out.push(ch);
                i += 4;
            }
            _ => return false,
        }
        i += 1;
        chunk_start = i;
    }
    if chunk_start < bytes.len() {
        let Ok(chunk) = std::str::from_utf8(&bytes[chunk_start..]) else {
            return false;
        };
        out.push_str(chunk);
    }
    true
}

#[inline]
fn parse_canonical_poll_line<'a>(
    line: &'a str,
    unescape_buf: &'a mut String,
) -> Option<ParsedLine<'a>> {
    let rest = line.as_bytes().strip_prefix(b"{\"tid\":")?;
    let (tid, rest) = parse_json_u64(rest)?;
    let rest = rest.strip_prefix(b",\"start_ns\":")?;
    let (start_ns, rest) = parse_json_u128(rest)?;
    let rest = rest.strip_prefix(b",\"end_ns\":")?;
    let (end_ns, rest) = parse_json_u128(rest)?;
    let rest = rest.strip_prefix(b",\"task_id\":")?;
    let (task_id, rest) = parse_json_u64(rest)?;
    let rest = rest.strip_prefix(b",\"label\":\"")?;
    let label_bytes = rest.strip_suffix(b"\"}")?;
    let label = if let Some(special_pos) = label_bytes
        .iter()
        .position(|&b| b < 0x20 || b == b'"' || b == b'\\')
    {
        if label_bytes[special_pos] != b'\\' {
            return None;
        }
        if !unescape_canonical_json_str(label_bytes, unescape_buf) {
            return None;
        }
        Cow::Borrowed(unescape_buf.as_str())
    } else {
        let label_start = line.len() - 2 - label_bytes.len();
        Cow::Borrowed(&line[label_start..line.len() - 2])
    };
    Some(ParsedLine::Poll {
        tid,
        start_ns,
        end_ns,
        task_id,
        label,
    })
}

fn parse_stitch_line<'a>(
    trimmed: &'a str,
    line_no: usize,
    unescape_buf: &'a mut String,
) -> Result<ParsedLine<'a>, LineParseError> {
    if let Some(poll) = parse_canonical_poll_line(trimmed, unescape_buf) {
        return Ok(poll);
    }

    let raw: RawStitchRecord<'_> = serde_json::from_str(trimmed).map_err(|err| LineParseError {
        message: format!("invalid task stitch JSON on line {line_no}: {err}"),
        is_eof: err.is_eof(),
    })?;

    match raw.kind.as_deref() {
        Some("spawn") => {
            let missing = if raw.tid.is_none() {
                Some("tid")
            } else if raw.ts_ns.is_none() {
                Some("ts_ns")
            } else if raw.task_id.is_none() {
                Some("task_id")
            } else if raw.label.is_none() {
                Some("label")
            } else {
                None
            };
            if let Some(field) = missing {
                return Err(LineParseError {
                    message: format!(
                        "invalid task stitch lifecycle JSON on line {line_no}: missing '{field}' field in spawn lifecycle event"
                    ),
                    is_eof: false,
                });
            }
            let is_span = raw
                .label
                .as_deref()
                .is_some_and(|label| label.starts_with("[span] "));
            Ok(ParsedLine::Spawn { is_span })
        }
        Some("terminate") => {
            let missing = if raw.tid.is_none() {
                Some("tid")
            } else if raw.ts_ns.is_none() {
                Some("ts_ns")
            } else if raw.task_id.is_none() {
                Some("task_id")
            } else {
                None
            };
            if let Some(field) = missing {
                return Err(LineParseError {
                    message: format!(
                        "invalid task stitch lifecycle JSON on line {line_no}: missing '{field}' field in terminate lifecycle event"
                    ),
                    is_eof: false,
                });
            }
            Ok(ParsedLine::Terminate)
        }
        Some("clock_anchor") => Ok(ParsedLine::ClockAnchor),
        Some(other) => Err(LineParseError {
            message: format!("unsupported task stitch record kind '{other}' on line {line_no}"),
            is_eof: false,
        }),
        None => {
            let (Some(tid), Some(start_ns), Some(end_ns), Some(task_id), Some(label)) =
                (raw.tid, raw.start_ns, raw.end_ns, raw.task_id, raw.label)
            else {
                return Err(LineParseError {
                    message: format!(
                        "invalid task stitch JSON on line {line_no}: missing required poll interval field"
                    ),
                    is_eof: false,
                });
            };
            Ok(ParsedLine::Poll {
                tid,
                start_ns,
                end_ns,
                task_id,
                label,
            })
        }
    }
}

#[derive(Default)]
struct StreamMeta {
    truncated_tail_dropped: bool,
    provenance_flags: u8,
    warnings: Vec<String>,
}

impl StreamMeta {
    fn record_truncated_jsonl_tail(&mut self, line_no: usize) {
        self.truncated_tail_dropped = true;
        self.warnings.push(format!(
            "ignored truncated trailing task stitch JSONL line (line {line_no})"
        ));
    }

    fn record_truncated_binary_tail(&mut self, offset: u64) {
        self.truncated_tail_dropped = true;
        self.warnings.push(format!(
            "ignored truncated trailing HSTL binary record (byte offset {offset})"
        ));
    }
}

#[derive(Clone, Copy)]
struct HstlHeader {
    base_unix_ns: u128,
    tick_numer: u32,
    tick_denom: u32,
    header_len: u64,
    flags: u8,
}

impl HstlHeader {
    #[inline]
    fn ticks_to_ns_u64(self, ticks: u64) -> u64 {
        if self.tick_numer == self.tick_denom {
            ticks
        } else {
            let scaled =
                (u128::from(ticks) * u128::from(self.tick_numer)) / u128::from(self.tick_denom);
            u64::try_from(scaled).unwrap_or(u64::MAX)
        }
    }

    #[inline]
    fn ticks_to_ns_u128(self, ticks: u64) -> u128 {
        if self.tick_numer == self.tick_denom {
            u128::from(ticks)
        } else {
            (u128::from(ticks) * u128::from(self.tick_numer)) / u128::from(self.tick_denom)
        }
    }
}

enum SnapshotTaskStorage {
    Exact { small: Vec<u32>, large: Vec<u64> },
    SparseHist(Vec<(u16, u32)>),
}

struct SnapshotTask {
    task_id: u64,
    label_id: usize,
    count: usize,
    total_busy_ns: u128,
    min_ns: u64,
    max_ns: u64,
    default_long_counts: [usize; 3],
    storage: SnapshotTaskStorage,
}

struct DecodedSnapshot {
    spawn_events: usize,
    terminate_events: usize,
    workers: Vec<(u64, usize, u128)>,
    tasks: Vec<SnapshotTask>,
}

struct PollChunk16<'a> {
    tid_idx: usize,
    header: HstlHeader,
    chunk_base_ticks: u64,
    records: &'a [[u8; 16]],
    label_count: usize,
    offset: u64,
}

trait StitchSink {
    fn define_binary_label(&mut self, label: &str);
    fn define_rayon_label(&mut self, label: &str) {
        self.define_binary_label(label);
    }
    fn define_binary_tid(&mut self, tid: u64);
    fn on_binary_poll(
        &mut self,
        tid_idx: Option<usize>,
        tid: u64,
        start_ns: u128,
        dur_ns: u64,
        task_id: u64,
        bin_label_id: usize,
    );
    fn on_binary_poll_chunk_16(&mut self, chunk: &PollChunk16<'_>) -> io::Result<()>;
    fn on_summary_snapshot(&mut self, snapshot: DecodedSnapshot, meta: &mut StreamMeta);
    fn on_text_record(&mut self, record: ParsedLine<'_>);
    fn on_spawn(&mut self);
    fn on_terminate(&mut self);
}

struct ChunkedReader<R> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
}

impl<R: Read> ChunkedReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0_u8; BINARY_READ_BUF_CAPACITY],
            pos: 0,
            end: 0,
            eof: false,
        }
    }

    #[inline]
    fn ensure(&mut self, need: usize) -> io::Result<bool> {
        if self.end - self.pos >= need {
            return Ok(true);
        }
        if self.eof {
            return Ok(false);
        }
        self.refill(need)
    }

    /// Fills up to `want` bytes into the internal buffer, returning the exact count available
    /// (`< want` only when EOF is reached).
    #[inline]
    fn fill_up_to(&mut self, want: usize) -> io::Result<usize> {
        let avail = self.end - self.pos;
        if avail >= want || self.eof {
            return Ok(avail.min(want));
        }
        let _ = self.refill(want)?;
        Ok((self.end - self.pos).min(want))
    }

    #[cold]
    fn refill(&mut self, need: usize) -> io::Result<bool> {
        let unread = self.end - self.pos;
        if self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.pos = 0;
            self.end = unread;
        }
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        while self.end < need {
            let n = self.reader.read(&mut self.buf[self.end..])?;
            if n == 0 {
                self.eof = true;
                return Ok(false);
            }
            self.end += n;
        }
        Ok(true)
    }

    #[inline]
    fn slice(&self, len: usize) -> &[u8] {
        &self.buf[self.pos..self.pos + len]
    }

    #[inline]
    fn consume(&mut self, len: usize) {
        self.pos += len;
    }

    fn read_exact_or_eof(&mut self, out: &mut [u8]) -> io::Result<bool> {
        let mut written = 0;
        while written < out.len() {
            let avail = self.end - self.pos;
            if avail > 0 {
                let take = avail.min(out.len() - written);
                out[written..written + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                written += take;
                continue;
            }
            if self.eof {
                return Ok(false);
            }
            self.pos = 0;
            self.end = 0;
            let n = self.reader.read(&mut out[written..])?;
            if n == 0 {
                self.eof = true;
                return Ok(false);
            }
            written += n;
        }
        Ok(true)
    }
}

#[inline]
fn le_u16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

#[inline]
fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

#[inline]
fn le_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

#[inline]
fn le_u128(b: &[u8]) -> u128 {
    u128::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15],
    ])
}

#[cold]
fn decode_hstl_label_def<R: Read>(
    r: &mut ChunkedReader<R>,
    offset: &mut u64,
    label_count: &mut usize,
    meta: &mut StreamMeta,
    sink: &mut impl StitchSink,
) -> io::Result<bool> {
    if !r.ensure(7)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let hdr = r.slice(7);
    let id = le_u32(&hdr[1..5]) as usize;
    let len = usize::from(le_u16(&hdr[5..7]));
    let total = 7 + len;
    if !r.ensure(total)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    if id != *label_count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL non-sequential label_id {id} (expected {}) at offset {}",
                *label_count, *offset
            ),
        ));
    }
    let text = std::str::from_utf8(&r.slice(total)[7..total]).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid UTF-8 in HSTL label at offset {}: {err}", *offset),
        )
    })?;
    if r.slice(1)[0] == TAG_RAYON_LABEL_DEF {
        meta.provenance_flags |= HSTL_FLAG_RAYON_JOBS;
        sink.define_rayon_label(text);
    } else {
        if text.starts_with("[span] ") {
            meta.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
        }
        sink.define_binary_label(text);
    }
    r.consume(total);
    *label_count += 1;
    *offset += total as u64;
    Ok(true)
}

#[cold]
fn decode_hstl_tid_def<R: Read>(
    r: &mut ChunkedReader<R>,
    offset: &mut u64,
    tids: &mut Vec<u64>,
    meta: &mut StreamMeta,
    sink: &mut impl StitchSink,
) -> io::Result<bool> {
    if !r.ensure(11)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let rec = r.slice(11);
    let idx = usize::from(le_u16(&rec[1..3]));
    let tid = le_u64(&rec[3..11]);
    r.consume(11);
    if idx != tids.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL non-sequential tid_idx {idx} (expected {}) at offset {}",
                tids.len(),
                *offset
            ),
        ));
    }
    tids.push(tid);
    sink.define_binary_tid(tid);
    *offset += 11;
    Ok(true)
}

#[cold]
fn decode_hstl_wide_poll<R: Read>(
    r: &mut ChunkedReader<R>,
    offset: &mut u64,
    label_count: usize,
    meta: &mut StreamMeta,
    sink: &mut impl StitchSink,
) -> io::Result<bool> {
    if !r.ensure(45)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let rec = r.slice(45);
    let label_id = le_u32(&rec[1..5]) as usize;
    let tid = le_u64(&rec[5..13]);
    let task_id = le_u64(&rec[13..21]);
    let start_ns = le_u128(&rec[21..37]);
    let dur_ns = le_u64(&rec[37..45]);
    r.consume(45);
    if label_id >= label_count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL wide poll references undefined label_id {label_id} at offset {}",
                *offset
            ),
        ));
    }
    sink.on_binary_poll(None, tid, start_ns, dur_ns, task_id, label_id);
    *offset += 45;
    Ok(true)
}

fn decode_hstl_poll_chunk_16<R: Read>(
    r: &mut ChunkedReader<R>,
    header: HstlHeader,
    offset: &mut u64,
    tids: &[u64],
    label_count: usize,
    meta: &mut StreamMeta,
    sink: &mut impl StitchSink,
) -> io::Result<bool> {
    if !r.ensure(16)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let hdr = r.slice(16);
    let tid_idx = usize::from(le_u16(&hdr[2..4]));
    let mut remaining = le_u32(&hdr[4..8]) as usize;
    let chunk_base_ticks = le_u64(&hdr[8..16]);
    r.consume(16);
    if tid_idx >= tids.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL chunk references undefined tid_idx {tid_idx} at offset {}",
                *offset
            ),
        ));
    }
    *offset += 16;

    let max_batch_polls = (BINARY_READ_BUF_CAPACITY / 16).max(1);
    while remaining > 0 {
        let batch = remaining.min(max_batch_polls);
        let want_bytes = batch * 16;
        let avail = r.fill_up_to(want_bytes)?;
        let complete = avail / 16;
        if complete > 0 {
            let byte_len = complete * 16;
            let (records, []) = r.slice(byte_len).as_chunks::<16>() else {
                unreachable!("byte_len is a multiple of 16");
            };
            sink.on_binary_poll_chunk_16(&PollChunk16 {
                tid_idx,
                header,
                chunk_base_ticks,
                records,
                label_count,
                offset: *offset,
            })?;
            r.consume(byte_len);
            *offset += byte_len as u64;
            remaining -= complete;
        }
        if complete < batch {
            meta.record_truncated_binary_tail(*offset);
            return Ok(false);
        }
    }
    Ok(true)
}

fn snapshot_take<'a>(
    payload: &'a [u8],
    cur: &mut usize,
    n: usize,
    offset: u64,
) -> io::Result<&'a [u8]> {
    let end = cur.checked_add(n).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSTL summary snapshot overflow at offset {offset}"),
        )
    })?;
    let slice = payload.get(*cur..end).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSTL summary snapshot truncated payload at offset {offset}"),
        )
    })?;
    *cur = end;
    Ok(slice)
}

fn parse_snapshot_task_storage(
    payload: &[u8],
    cur: &mut usize,
    mode: u8,
    offset: u64,
) -> io::Result<SnapshotTaskStorage> {
    match mode {
        0 => {
            let sc = usize::from(le_u16(snapshot_take(payload, cur, 2, offset)?));
            let small_bytes = snapshot_take(payload, cur, sc * 4, offset)?;
            let (chunks, []) = small_bytes.as_chunks::<4>() else {
                unreachable!("sc * 4 is a multiple of 4");
            };
            let small = chunks.iter().map(|b| u32::from_le_bytes(*b)).collect();
            let lc = usize::from(le_u16(snapshot_take(payload, cur, 2, offset)?));
            let large_bytes = snapshot_take(payload, cur, lc * 8, offset)?;
            let (l_chunks, []) = large_bytes.as_chunks::<8>() else {
                unreachable!("lc * 8 is a multiple of 8");
            };
            let large = l_chunks.iter().map(|b| u64::from_le_bytes(*b)).collect();
            Ok(SnapshotTaskStorage::Exact { small, large })
        }
        1 => {
            let nc = usize::from(le_u16(snapshot_take(payload, cur, 2, offset)?));
            let pairs_bytes = snapshot_take(payload, cur, nc * 6, offset)?;
            let (p_chunks, []) = pairs_bytes.as_chunks::<6>() else {
                unreachable!("nc * 6 is a multiple of 6");
            };
            let mut pairs = Vec::with_capacity(nc);
            for b in p_chunks {
                let idx = le_u16(&b[0..2]);
                let cnt = le_u32(&b[2..6]);
                if usize::from(idx) >= LOG_HIST_BUCKETS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "HSTL summary snapshot invalid histogram bucket {idx} at offset {offset}"
                        ),
                    ));
                }
                pairs.push((idx, cnt));
            }
            Ok(SnapshotTaskStorage::SparseHist(pairs))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSTL summary snapshot unknown mode {other} at offset {offset}"),
        )),
    }
}

fn parse_snapshot_payload(
    payload: &[u8],
    label_count: usize,
    offset: u64,
) -> io::Result<DecodedSnapshot> {
    let mut cur = 0_usize;
    let spawn_events =
        usize::try_from(le_u64(snapshot_take(payload, &mut cur, 8, offset)?)).unwrap_or(usize::MAX);
    let terminate_events =
        usize::try_from(le_u64(snapshot_take(payload, &mut cur, 8, offset)?)).unwrap_or(usize::MAX);
    let worker_count = le_u32(snapshot_take(payload, &mut cur, 4, offset)?) as usize;
    if worker_count.saturating_mul(32) > payload.len().saturating_sub(cur) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSTL summary snapshot worker_count out of bounds at offset {offset}"),
        ));
    }
    let mut workers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let w = snapshot_take(payload, &mut cur, 32, offset)?;
        let tid = le_u64(&w[0..8]);
        let polls = usize::try_from(le_u64(&w[8..16])).unwrap_or(usize::MAX);
        let busy = le_u128(&w[16..32]);
        workers.push((tid, polls, busy));
    }

    let task_count = le_u32(snapshot_take(payload, &mut cur, 4, offset)?) as usize;
    if task_count.saturating_mul(77) > payload.len().saturating_sub(cur) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HSTL summary snapshot task_count out of bounds at offset {offset}"),
        ));
    }
    let mut tasks = Vec::with_capacity(task_count);
    for _ in 0..task_count {
        let hdr = snapshot_take(payload, &mut cur, 77, offset)?;
        let task_id = le_u64(&hdr[0..8]);
        let label_id = le_u32(&hdr[8..12]) as usize;
        if label_id >= label_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("HSTL summary snapshot undefined label_id {label_id} at offset {offset}"),
            ));
        }
        let count = usize::try_from(le_u64(&hdr[12..20])).unwrap_or(usize::MAX);
        let total_busy_ns = le_u128(&hdr[20..36]);
        let min_ns = le_u64(&hdr[36..44]);
        let max_ns = le_u64(&hdr[44..52]);
        let default_long_counts = [
            usize::try_from(le_u64(&hdr[52..60])).unwrap_or(usize::MAX),
            usize::try_from(le_u64(&hdr[60..68])).unwrap_or(usize::MAX),
            usize::try_from(le_u64(&hdr[68..76])).unwrap_or(usize::MAX),
        ];
        let storage = parse_snapshot_task_storage(payload, &mut cur, hdr[76], offset)?;
        tasks.push(SnapshotTask {
            task_id,
            label_id,
            count,
            total_busy_ns,
            min_ns,
            max_ns,
            default_long_counts,
            storage,
        });
    }

    Ok(DecodedSnapshot {
        spawn_events,
        terminate_events,
        workers,
        tasks,
    })
}

#[cold]
fn decode_hstl_summary_snapshot<R: Read>(
    r: &mut ChunkedReader<R>,
    offset: &mut u64,
    label_count: usize,
    meta: &mut StreamMeta,
    sink: &mut impl StitchSink,
) -> io::Result<bool> {
    if !r.ensure(5)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let payload_len = le_u32(&r.slice(5)[1..5]) as usize;
    if payload_len > MAX_SNAPSHOT_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL summary snapshot payload too large ({payload_len} bytes) at offset {}",
                *offset
            ),
        ));
    }
    r.consume(5);
    let mut payload = vec![0_u8; payload_len];
    if !r.read_exact_or_eof(&mut payload)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let decoded = parse_snapshot_payload(&payload, label_count, *offset)?;
    sink.on_summary_snapshot(decoded, meta);
    *offset += 5 + payload_len as u64;
    Ok(true)
}

fn decode_hstl_compact_poll<R: Read>(
    r: &mut ChunkedReader<R>,
    header: HstlHeader,
    offset: &mut u64,
    tids: &[u64],
    label_count: usize,
    meta: &mut StreamMeta,
    sink: &mut impl StitchSink,
) -> io::Result<bool> {
    if !r.ensure(24)? {
        meta.record_truncated_binary_tail(*offset);
        return Ok(false);
    }
    let rec = r.slice(24);
    let tid_idx = usize::from(le_u16(&rec[2..4]));
    let label_id = le_u32(&rec[4..8]) as usize;
    let dur_ns = le_u32(&rec[8..12]);
    let task_id = u64::from(le_u32(&rec[12..16]));
    let start_delta_ns = le_u64(&rec[16..24]);
    r.consume(24);
    let Some(&tid) = tids.get(tid_idx) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL poll references undefined tid_idx {tid_idx} at offset {}",
                *offset
            ),
        ));
    };
    if label_id >= label_count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "HSTL poll references undefined label_id {label_id} at offset {}",
                *offset
            ),
        ));
    }
    let start_ns = header
        .base_unix_ns
        .saturating_add(u128::from(start_delta_ns));
    sink.on_binary_poll(
        Some(tid_idx),
        tid,
        start_ns,
        u64::from(dur_ns),
        task_id,
        label_id,
    );
    *offset += 24;
    Ok(true)
}

/// Streams an `HSTL` v1/v2 binary log (after its header) using plain `Read` into a single
/// reused 64 KiB buffer — zero `mmap`, zero `unsafe`.
fn stream_hstl_body<R: Read>(
    reader: R,
    header: HstlHeader,
    sink: &mut impl StitchSink,
) -> io::Result<StreamMeta> {
    let mut meta = StreamMeta {
        provenance_flags: header.flags & HSTL_KNOWN_FLAGS,
        ..StreamMeta::default()
    };
    let mut r = ChunkedReader::new(reader);
    let mut tids: Vec<u64> = Vec::new();
    let mut label_count = 0_usize;
    let mut offset = header.header_len;

    while r.ensure(1)? {
        let tag = r.slice(1)[0];
        let keep_going = match tag {
            TAG_POLL_CHUNK_16 => decode_hstl_poll_chunk_16(
                &mut r,
                header,
                &mut offset,
                &tids,
                label_count,
                &mut meta,
                sink,
            )?,
            TAG_POLL_COMPACT => decode_hstl_compact_poll(
                &mut r,
                header,
                &mut offset,
                &tids,
                label_count,
                &mut meta,
                sink,
            )?,
            TAG_POLL_WIDE => {
                decode_hstl_wide_poll(&mut r, &mut offset, label_count, &mut meta, sink)?
            }
            TAG_LABEL_DEF | TAG_RAYON_LABEL_DEF => {
                decode_hstl_label_def(&mut r, &mut offset, &mut label_count, &mut meta, sink)?
            }
            TAG_TID_DEF => decode_hstl_tid_def(&mut r, &mut offset, &mut tids, &mut meta, sink)?,
            TAG_SPAWN => {
                if r.ensure(37)? {
                    let label_id = le_u32(&r.slice(37)[1..5]) as usize;
                    r.consume(37);
                    if label_id >= label_count {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "HSTL spawn references undefined label_id {label_id} at offset {offset}"
                            ),
                        ));
                    }
                    sink.on_spawn();
                    offset += 37;
                    true
                } else {
                    meta.record_truncated_binary_tail(offset);
                    false
                }
            }
            TAG_TERMINATE => {
                if r.ensure(33)? {
                    r.consume(33);
                    sink.on_terminate();
                    offset += 33;
                    true
                } else {
                    meta.record_truncated_binary_tail(offset);
                    false
                }
            }
            TAG_SUMMARY_SNAPSHOT => {
                decode_hstl_summary_snapshot(&mut r, &mut offset, label_count, &mut meta, sink)?
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown HSTL task stitch record tag {other:#x} at offset {offset}"),
                ));
            }
        };
        if !keep_going {
            break;
        }
    }

    Ok(meta)
}

fn read_prefix_up_to<const N: usize>(
    reader: &mut impl Read,
    buf: &mut [u8; N],
) -> io::Result<usize> {
    let mut filled = 0;
    while filled < N {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Auto-detects `HSTL` v1/v2 binary vs legacy JSONL from any `Read` source without reopening or
/// using `mmap`.
fn stream_auto_reader<R: Read>(
    mut reader: R,
    sink: &mut impl StitchSink,
) -> io::Result<StreamMeta> {
    let mut head = [0_u8; HSTL_V1_HEADER_LEN];
    let n = read_prefix_up_to(&mut reader, &mut head)?;
    if n == 0 {
        return Ok(StreamMeta::default());
    }
    if n >= HSTL_MAGIC.len() && &head[0..4] == HSTL_MAGIC {
        if n < HSTL_V1_HEADER_LEN {
            let mut meta = StreamMeta::default();
            meta.record_truncated_binary_tail(0);
            return Ok(meta);
        }
        let version = head[4];
        let base_unix_ns = le_u128(&head[8..24]);
        let header = match version {
            HSTL_V1_VERSION => {
                if head[5..8] != [0, 0, 0] {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported non-zero HSTL header flags",
                    ));
                }
                HstlHeader {
                    base_unix_ns,
                    tick_numer: 1,
                    tick_denom: 1,
                    header_len: HSTL_V1_HEADER_LEN as u64,
                    flags: 0,
                }
            }
            HSTL_V2_VERSION => {
                if head[5] & !HSTL_KNOWN_FLAGS != 0 || head[6..8] != [0, 0] {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported non-zero HSTL header flags",
                    ));
                }
                let mut ext = [0_u8; HSTL_V2_HEADER_LEN - HSTL_V1_HEADER_LEN];
                let ext_n = read_prefix_up_to(&mut reader, &mut ext)?;
                if ext_n < ext.len() {
                    let mut meta = StreamMeta::default();
                    meta.record_truncated_binary_tail(HSTL_V1_HEADER_LEN as u64);
                    return Ok(meta);
                }
                let tick_numer = le_u32(&ext[0..4]);
                let tick_denom = le_u32(&ext[4..8]);
                if tick_numer == 0 || tick_denom == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid zero timebase in HSTL v2 header",
                    ));
                }
                HstlHeader {
                    base_unix_ns,
                    tick_numer,
                    tick_denom,
                    header_len: HSTL_V2_HEADER_LEN as u64,
                    flags: head[5],
                }
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported HSTL task stitch format version {other}"),
                ));
            }
        };
        return stream_hstl_body(reader, header, sink);
    }

    let chained = Cursor::new(head[..n].to_vec()).chain(reader);
    let buf_reader = BufReader::with_capacity(STREAM_BUF_CAPACITY, chained);
    stream_jsonl_reader(buf_reader, |record| sink.on_text_record(record))
}

fn stream_jsonl_reader<R: BufRead>(
    mut reader: R,
    mut on_record: impl FnMut(ParsedLine<'_>),
) -> io::Result<StreamMeta> {
    let mut meta = StreamMeta::default();
    let mut line_buf = Vec::with_capacity(512);
    let mut unescape_buf = String::new();
    let mut line_no = 0usize;

    loop {
        line_buf.clear();
        let read = reader.read_until(b'\n', &mut line_buf)?;
        if read == 0 {
            break;
        }
        line_no += 1;
        let has_newline = line_buf.last() == Some(&b'\n');
        let slice = if has_newline {
            &line_buf[..line_buf.len() - 1]
        } else {
            &line_buf[..]
        };
        if slice.iter().all(u8::is_ascii_whitespace) {
            continue;
        }

        let text = match std::str::from_utf8(slice) {
            Ok(s) => s,
            Err(err) => {
                if !has_newline && err.error_len().is_none() {
                    meta.record_truncated_jsonl_tail(line_no);
                    break;
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, err));
            }
        };

        let trimmed = text.trim();
        match parse_stitch_line(trimmed, line_no, &mut unescape_buf) {
            Ok(record) => on_record(record),
            Err(err) if !has_newline && err.is_eof => {
                meta.record_truncated_jsonl_tail(line_no);
                break;
            }
            Err(err) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, err.message));
            }
        }
    }

    Ok(meta)
}

fn stream_jsonl_str(
    jsonl: &str,
    mut on_record: impl FnMut(ParsedLine<'_>),
) -> Result<StreamMeta, String> {
    let mut meta = StreamMeta::default();
    let mut unescape_buf = String::new();
    let mut line_no = 0usize;

    for raw in jsonl.split_inclusive('\n') {
        line_no += 1;
        let has_newline = raw.ends_with('\n');
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_stitch_line(trimmed, line_no, &mut unescape_buf) {
            Ok(record) => on_record(record),
            Err(err) if !has_newline && err.is_eof => {
                meta.record_truncated_jsonl_tail(line_no);
                break;
            }
            Err(err) => return Err(err.message),
        }
    }

    Ok(meta)
}

#[inline]
pub(super) fn percentile_index(len: usize, permille: usize) -> usize {
    let rank = len.saturating_mul(permille).div_ceil(1000);
    rank.saturating_sub(1).min(len - 1)
}

#[inline]
fn select_next_percentile<T: Ord + Copy>(
    rest: &mut [T],
    prev_idx: usize,
    target_idx: usize,
    prev_val: T,
) -> (T, usize, &mut [T]) {
    if target_idx == prev_idx {
        return (prev_val, prev_idx, rest);
    }
    let rel = target_idx - prev_idx - 1;
    let (_, &mut val, next_rest) = rest.select_nth_unstable(rel);
    (val, target_idx, next_rest)
}

fn select_exact_percentiles<T: Ord + Copy + Into<u64>>(
    durations: &mut [T],
) -> (u64, u64, u64, u64) {
    let len = durations.len();
    if len == 0 {
        return (0, 0, 0, 0);
    }
    let idx_50 = percentile_index(len, 500);
    let idx_95 = percentile_index(len, 950);
    let idx_99 = percentile_index(len, 990);
    let idx_999 = percentile_index(len, 999);

    let (_, &mut p50, rest) = durations.select_nth_unstable(idx_50);
    let (p95, prev_idx, rest) = select_next_percentile(rest, idx_50, idx_95, p50);
    let (p99, prev_idx, rest) = select_next_percentile(rest, prev_idx, idx_99, p95);
    let (p99_9, _, _) = select_next_percentile(rest, prev_idx, idx_999, p99);
    (p50.into(), p95.into(), p99.into(), p99_9.into())
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn hist_bucket_index(val: u64) -> usize {
    if val < LOG_HIST_LINEAR as u64 {
        return val as usize;
    }
    let exp = val.ilog2();
    if exp > LOG_HIST_MAX_EXP {
        return LOG_HIST_BUCKETS - 1;
    }
    let shift = exp - LOG_HIST_MIN_EXP;
    let sub = ((val >> shift) & ((LOG_HIST_SUB_BUCKETS as u64) - 1)) as usize;
    LOG_HIST_LINEAR + ((exp - LOG_HIST_MIN_EXP) as usize) * LOG_HIST_SUB_BUCKETS + sub
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn hist_bucket_lo(idx: usize) -> Option<u64> {
    if idx < LOG_HIST_LINEAR {
        return Some(idx as u64);
    }
    if idx >= LOG_HIST_BUCKETS - 1 {
        return None;
    }
    let rel = idx - LOG_HIST_LINEAR;
    let exp = LOG_HIST_MIN_EXP + (rel / LOG_HIST_SUB_BUCKETS) as u32;
    let sub = (rel % LOG_HIST_SUB_BUCKETS) as u64;
    let shift = exp - LOG_HIST_MIN_EXP;
    Some((1_u64 << exp) | (sub << shift))
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn hist_bucket_value(idx: usize, exact_min: u64, exact_max: u64) -> u64 {
    if idx < LOG_HIST_LINEAR {
        return (idx as u64).clamp(exact_min, exact_max);
    }
    if idx >= LOG_HIST_BUCKETS - 1 {
        return exact_max;
    }
    let rel = idx - LOG_HIST_LINEAR;
    let exp = LOG_HIST_MIN_EXP + (rel / LOG_HIST_SUB_BUCKETS) as u32;
    let sub = (rel % LOG_HIST_SUB_BUCKETS) as u64;
    let shift = exp - LOG_HIST_MIN_EXP;
    let lo = (1_u64 << exp) | (sub << shift);
    let half = if shift == 0 { 0 } else { 1_u64 << (shift - 1) };
    lo.saturating_add(half).clamp(exact_min, exact_max)
}

#[derive(Debug)]
enum DurationStorage {
    Exact { small: Vec<u32>, large: Vec<u64> },
    LogHist(Box<[u32]>),
}

/// Hybrid bounded-memory duration sketch: exact nearest-rank up to 512 samples (`2 KiB`),
/// spilling automatically into a fixed ~5.1 KiB log-linear HDR histogram above that while
/// keeping `count`, `total_busy_ns`, `min_ns`, `max_ns`, and `long_polls` 100% exact.
#[derive(Debug)]
pub(super) struct DurationSketch {
    count: usize,
    total_busy_ns: u128,
    min_ns: u64,
    max_ns: u64,
    long_counts: SmallVec<[usize; 4]>,
    storage: DurationStorage,
}

impl DurationSketch {
    pub(super) fn new(threshold_count: usize) -> Self {
        Self {
            count: 0,
            total_busy_ns: 0,
            min_ns: u64::MAX,
            max_ns: 0,
            long_counts: smallvec::smallvec![0; threshold_count],
            storage: DurationStorage::Exact {
                small: Vec::new(),
                large: Vec::new(),
            },
        }
    }

    #[inline]
    pub(super) fn record(&mut self, dur_ns: u64, thresholds_ns: &[u64], min_threshold_ns: u64) {
        self.count += 1;
        self.total_busy_ns = self.total_busy_ns.saturating_add(u128::from(dur_ns));
        if dur_ns < self.min_ns {
            self.min_ns = dur_ns;
        }
        if dur_ns > self.max_ns {
            self.max_ns = dur_ns;
        }
        if dur_ns >= min_threshold_ns {
            for (count, &threshold) in self.long_counts.iter_mut().zip(thresholds_ns) {
                *count += usize::from(dur_ns >= threshold);
            }
        }
        match &mut self.storage {
            DurationStorage::Exact { small, large } => {
                if self.count <= EXACT_SPILL_THRESHOLD {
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
                    self.storage = DurationStorage::LogHist(hist);
                }
            }
            DurationStorage::LogHist(hist) => {
                let idx = hist_bucket_index(dur_ns);
                hist[idx] = hist[idx].saturating_add(1);
            }
        }
    }

    fn promote_to_hist(&mut self) -> &mut [u32] {
        if let DurationStorage::Exact { small, large } = &self.storage {
            let mut hist = vec![0_u32; LOG_HIST_BUCKETS].into_boxed_slice();
            for &v in small {
                let idx = hist_bucket_index(u64::from(v));
                hist[idx] = hist[idx].saturating_add(1);
            }
            for &v in large {
                let idx = hist_bucket_index(v);
                hist[idx] = hist[idx].saturating_add(1);
            }
            self.storage = DurationStorage::LogHist(hist);
        }
        match &mut self.storage {
            DurationStorage::LogHist(hist) => hist,
            DurationStorage::Exact { .. } => unreachable!("promoted to LogHist"),
        }
    }

    fn merge_snapshot(&mut self, snap: SnapshotTask, thresholds_ns: &[u64]) -> bool {
        if snap.count == 0 {
            return false;
        }
        match snap.storage {
            SnapshotTaskStorage::Exact { small, large } => {
                let min_t = thresholds_ns.iter().copied().min().unwrap_or(u64::MAX);
                for v in small {
                    self.record(u64::from(v), thresholds_ns, min_t);
                }
                for v in large {
                    self.record(v, thresholds_ns, min_t);
                }
                false
            }
            SnapshotTaskStorage::SparseHist(pairs) => {
                self.count += snap.count;
                self.total_busy_ns = self.total_busy_ns.saturating_add(snap.total_busy_ns);
                if snap.min_ns < self.min_ns {
                    self.min_ns = snap.min_ns;
                }
                if snap.max_ns > self.max_ns {
                    self.max_ns = snap.max_ns;
                }
                let mut estimated = false;
                for (dst, &threshold) in self.long_counts.iter_mut().zip(thresholds_ns) {
                    if let Some(pos) = DEFAULT_LONG_POLL_THRESHOLDS_NS
                        .iter()
                        .position(|&t| t == threshold)
                    {
                        *dst += snap.default_long_counts[pos];
                    } else if threshold > snap.max_ns {
                        // Exact: no sample in this snapshot reaches `threshold`.
                    } else if threshold <= snap.min_ns {
                        *dst += snap.count;
                    } else {
                        let min_bucket = hist_bucket_index(threshold);
                        let boundary_is_exact = hist_bucket_lo(min_bucket) == Some(threshold);
                        let mut est = 0_usize;
                        let mut straddles_nonzero = false;
                        for &(idx, cnt) in &pairs {
                            let idx_u = usize::from(idx);
                            if idx_u >= min_bucket {
                                est += cnt as usize;
                                if idx_u == min_bucket && cnt > 0 && !boundary_is_exact {
                                    straddles_nonzero = true;
                                }
                            }
                        }
                        if straddles_nonzero {
                            estimated = true;
                        }
                        *dst += est;
                    }
                }
                let hist = self.promote_to_hist();
                for (idx, cnt) in pairs {
                    let slot = &mut hist[usize::from(idx)];
                    *slot = slot.saturating_add(cnt);
                }
                estimated
            }
        }
    }

    fn merge_from(&mut self, other: &Self) {
        if other.count == 0 {
            return;
        }
        let combined_count = self.count + other.count;
        self.count = combined_count;
        self.total_busy_ns = self.total_busy_ns.saturating_add(other.total_busy_ns);
        if other.min_ns < self.min_ns {
            self.min_ns = other.min_ns;
        }
        if other.max_ns > self.max_ns {
            self.max_ns = other.max_ns;
        }
        for (dst, &src) in self.long_counts.iter_mut().zip(&other.long_counts) {
            *dst += src;
        }

        if combined_count <= EXACT_SPILL_THRESHOLD
            && let (
                DurationStorage::Exact { small, large },
                DurationStorage::Exact {
                    small: other_small,
                    large: other_large,
                },
            ) = (&mut self.storage, &other.storage)
        {
            small.extend_from_slice(other_small);
            large.extend_from_slice(other_large);
            return;
        }

        let hist = self.promote_to_hist();
        match &other.storage {
            DurationStorage::Exact { small, large } => {
                for &v in small {
                    let idx = hist_bucket_index(u64::from(v));
                    hist[idx] = hist[idx].saturating_add(1);
                }
                for &v in large {
                    let idx = hist_bucket_index(v);
                    hist[idx] = hist[idx].saturating_add(1);
                }
            }
            DurationStorage::LogHist(other_hist) => {
                for (dst, &src) in hist.iter_mut().zip(other_hist.iter()) {
                    *dst = dst.saturating_add(src);
                }
            }
        }
    }

    pub(super) fn into_stats(mut self, thresholds_ns: &[u64]) -> PollDurationStats {
        let mut long_polls = BTreeMap::new();
        for (&threshold, count) in thresholds_ns.iter().zip(self.long_counts) {
            long_polls.insert(threshold, count);
        }
        if self.count == 0 {
            return PollDurationStats {
                count: 0,
                total_busy_ns: 0,
                p50_ns: 0,
                p95_ns: 0,
                p99_ns: 0,
                p99_9_ns: 0,
                max_ns: 0,
                long_polls,
            };
        }
        let (p50_ns, p95_ns, p99_ns, p99_9_ns) = match &mut self.storage {
            DurationStorage::Exact { small, large } => {
                if large.is_empty() {
                    select_exact_percentiles(small)
                } else {
                    let mut all = Vec::with_capacity(small.len() + large.len());
                    all.extend(small.iter().map(|&v| u64::from(v)));
                    all.extend_from_slice(large);
                    select_exact_percentiles(&mut all)
                }
            }
            DurationStorage::LogHist(hist) => {
                let r50 = percentile_index(self.count, 500) + 1;
                let r95 = percentile_index(self.count, 950) + 1;
                let r99 = percentile_index(self.count, 990) + 1;
                let r999 = percentile_index(self.count, 999) + 1;
                let mut cum = 0_usize;
                let mut p50 = None;
                let mut p95 = None;
                let mut p99 = None;
                let mut p99_9 = None;
                for (idx, &cnt) in hist.iter().enumerate() {
                    if cnt == 0 {
                        continue;
                    }
                    cum += cnt as usize;
                    if p50.is_none() && cum >= r50 {
                        p50 = Some(hist_bucket_value(idx, self.min_ns, self.max_ns));
                    }
                    if p95.is_none() && cum >= r95 {
                        p95 = Some(hist_bucket_value(idx, self.min_ns, self.max_ns));
                    }
                    if p99.is_none() && cum >= r99 {
                        p99 = Some(hist_bucket_value(idx, self.min_ns, self.max_ns));
                    }
                    if p99_9.is_none() && cum >= r999 {
                        p99_9 = Some(hist_bucket_value(idx, self.min_ns, self.max_ns));
                        break;
                    }
                }
                (
                    p50.unwrap_or(self.max_ns),
                    p95.unwrap_or(self.max_ns),
                    p99.unwrap_or(self.max_ns),
                    p99_9.unwrap_or(self.max_ns),
                )
            }
        };
        PollDurationStats {
            count: self.count,
            total_busy_ns: self.total_busy_ns,
            p50_ns,
            p95_ns,
            p99_ns,
            p99_9_ns,
            max_ns: self.max_ns,
            long_polls,
        }
    }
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

fn task_sketch_entry<'a>(
    by_task: &'a mut FxHashMap<(u64, u32), DurationSketch>,
    default_task_label: &mut FxHashMap<u64, u32>,
    label_is_default: &[bool],
    task_id: u64,
    label_id: u32,
    thresholds_len: usize,
) -> &'a mut DurationSketch {
    let is_default = label_is_default[label_id as usize];
    if task_id != 0 {
        if !is_default {
            if let Some(prev_label_id) = default_task_label.remove(&task_id)
                && prev_label_id != label_id
                && let Some(prev_sketch) = by_task.remove(&(task_id, prev_label_id))
            {
                let entry = by_task
                    .entry((task_id, label_id))
                    .or_insert_with(|| DurationSketch::new(thresholds_len));
                entry.merge_from(&prev_sketch);
                return entry;
            }
        } else if !by_task.contains_key(&(task_id, label_id)) {
            default_task_label.entry(task_id).or_insert(label_id);
        }
    }
    by_task
        .entry((task_id, label_id))
        .or_insert_with(|| DurationSketch::new(thresholds_len))
}

struct SummaryAccumulator<'t> {
    thresholds_ns: &'t [u64],
    min_threshold_ns: u64,
    interner: LabelInterner,
    label_is_default: Vec<bool>,
    bin_label_map: Vec<u32>,
    bin_workers: Vec<(u64, usize, u128)>,
    by_task: FxHashMap<(u64, u32), DurationSketch>,
    default_task_label: FxHashMap<u64, u32>,
    by_worker: FxHashMap<u64, (usize, u128)>,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
    long_polls_estimated: bool,
    provenance_flags: u8,
}

#[derive(Clone, Copy)]
struct SummaryCounts {
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
    long_polls_estimated: bool,
}

fn finalize_stitch_summary<I>(
    tasks: I,
    by_worker: FxHashMap<u64, (usize, u128)>,
    counts: SummaryCounts,
    long_poll_thresholds_ns: &[u64],
    meta: StreamMeta,
) -> StitchLogSummary
where
    I: ExactSizeIterator<Item = (u64, String, DurationSketch)>,
{
    let task_count = tasks.len();
    let single_task = task_count == 1;
    let mut by_task = Vec::with_capacity(task_count);
    let mut overall_sketch = DurationSketch::new(long_poll_thresholds_ns.len());
    let mut single_task_stats = None;

    for (task_id, label, sketch) in tasks {
        if !single_task {
            overall_sketch.merge_from(&sketch);
        }
        let stats = sketch.into_stats(long_poll_thresholds_ns);
        if single_task {
            single_task_stats = Some(stats.clone());
        }
        by_task.push(TaskPollSummary {
            task_id,
            label,
            stats,
        });
    }

    let overall =
        single_task_stats.unwrap_or_else(|| overall_sketch.into_stats(long_poll_thresholds_ns));

    by_task.sort_by(|left, right| {
        right
            .stats
            .total_busy_ns
            .cmp(&left.stats.total_busy_ns)
            .then_with(|| right.stats.count.cmp(&left.stats.count))
            .then_with(|| left.task_id.cmp(&right.task_id))
            .then_with(|| left.label.cmp(&right.label))
    });

    let total_busy = overall.total_busy_ns;
    let mut workers = by_worker
        .into_iter()
        .map(|(tid, (poll_count, total_busy_ns))| {
            #[allow(clippy::cast_precision_loss)]
            let share_pct = if total_busy == 0 {
                0.0
            } else {
                (total_busy_ns as f64 / total_busy as f64) * 100.0
            };
            WorkerBalanceSummary {
                tid,
                poll_count,
                total_busy_ns,
                share_pct,
            }
        })
        .collect::<Vec<_>>();
    workers.sort_by(|left, right| {
        right
            .total_busy_ns
            .cmp(&left.total_busy_ns)
            .then_with(|| right.poll_count.cmp(&left.poll_count))
            .then_with(|| left.tid.cmp(&right.tid))
    });

    StitchLogSummary {
        overall,
        by_task,
        workers,
        spawn_events: counts.spawn_events,
        terminate_events: counts.terminate_events,
        skipped_reversed_intervals: counts.skipped_reversed_intervals,
        truncated_tail_dropped: meta.truncated_tail_dropped,
        long_polls_estimated: counts.long_polls_estimated,
        has_instrumented_futures: meta.provenance_flags & HSTL_FLAG_INSTRUMENTED_FUTURES != 0,
        has_tracing_spans: meta.provenance_flags & HSTL_FLAG_TRACING_SPANS != 0,
        has_runtime_hooks: meta.provenance_flags & HSTL_FLAG_RUNTIME_HOOKS != 0
            || (counts.spawn_events > 0 && meta.provenance_flags & HSTL_FLAG_RAYON_JOBS == 0),
        has_rayon_jobs: meta.provenance_flags & HSTL_FLAG_RAYON_JOBS != 0,
        warnings: meta.warnings,
    }
}

impl<'t> SummaryAccumulator<'t> {
    fn new(thresholds_ns: &'t [u64]) -> Self {
        let min_threshold_ns = thresholds_ns.iter().copied().min().unwrap_or(u64::MAX);
        Self {
            thresholds_ns,
            min_threshold_ns,
            interner: LabelInterner::new(),
            label_is_default: Vec::new(),
            bin_label_map: Vec::new(),
            bin_workers: Vec::new(),
            by_task: FxHashMap::default(),
            default_task_label: FxHashMap::default(),
            by_worker: FxHashMap::default(),
            spawn_events: 0,
            terminate_events: 0,
            skipped_reversed_intervals: 0,
            long_polls_estimated: false,
            provenance_flags: 0,
        }
    }

    #[inline]
    fn intern_label(&mut self, label: &str) -> u32 {
        let id = self.interner.intern(label);
        if id as usize == self.label_is_default.len() {
            self.label_is_default.push(is_default_location_label(label));
        }
        id
    }

    #[inline]
    fn record_binary_task_poll(&mut self, task_id: u64, bin_label_id: usize, dur_ns: u64) {
        let label_id = self.bin_label_map[bin_label_id];
        let entry = task_sketch_entry(
            &mut self.by_task,
            &mut self.default_task_label,
            &self.label_is_default,
            task_id,
            label_id,
            self.thresholds_ns.len(),
        );
        entry.record(dur_ns, self.thresholds_ns, self.min_threshold_ns);
    }

    fn finish(mut self, mut meta: StreamMeta) -> StitchLogSummary {
        meta.provenance_flags |= self.provenance_flags;
        for (tid, poll_count, busy_ns) in self.bin_workers {
            if poll_count > 0 {
                let entry = self.by_worker.entry(tid).or_default();
                entry.0 += poll_count;
                entry.1 = entry.1.saturating_add(busy_ns);
            }
        }
        let labels = self.interner.into_labels();
        let tasks = self
            .by_task
            .into_iter()
            .map(|((task_id, label_id), sketch)| {
                (task_id, labels[label_id as usize].to_string(), sketch)
            });
        finalize_stitch_summary(
            tasks,
            self.by_worker,
            SummaryCounts {
                spawn_events: self.spawn_events,
                terminate_events: self.terminate_events,
                skipped_reversed_intervals: self.skipped_reversed_intervals,
                long_polls_estimated: self.long_polls_estimated,
            },
            self.thresholds_ns,
            meta,
        )
    }
}

impl StitchSink for SummaryAccumulator<'_> {
    fn define_binary_label(&mut self, label: &str) {
        let id = self.intern_label(label);
        self.bin_label_map.push(id);
    }

    fn define_binary_tid(&mut self, tid: u64) {
        self.bin_workers.push((tid, 0, 0));
    }

    #[inline]
    fn on_binary_poll(
        &mut self,
        tid_idx: Option<usize>,
        tid: u64,
        _start_ns: u128,
        dur_ns: u64,
        task_id: u64,
        bin_label_id: usize,
    ) {
        if let Some(idx) = tid_idx {
            let worker = &mut self.bin_workers[idx];
            worker.1 += 1;
            worker.2 = worker.2.saturating_add(u128::from(dur_ns));
        } else {
            let worker = self.by_worker.entry(tid).or_default();
            worker.0 += 1;
            worker.1 = worker.1.saturating_add(u128::from(dur_ns));
        }
        self.record_binary_task_poll(task_id, bin_label_id, dur_ns);
    }

    fn on_binary_poll_chunk_16(&mut self, chunk: &PollChunk16<'_>) -> io::Result<()> {
        let mut chunk_busy = 0_u128;
        let unity = chunk.header.tick_numer == chunk.header.tick_denom;

        for (i, rec) in chunk.records.iter().enumerate() {
            let dur_ticks = u64::from(le_u32(&rec[4..8]));
            let task_id = u64::from(le_u32(&rec[8..12]));
            let label_id = le_u32(&rec[12..16]) as usize;
            if label_id >= chunk.label_count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "HSTL chunk poll references undefined label_id {label_id} at offset {}",
                        chunk.offset + (i * 16) as u64
                    ),
                ));
            }
            let dur_ns = if unity {
                dur_ticks
            } else {
                chunk.header.ticks_to_ns_u64(dur_ticks)
            };
            chunk_busy = chunk_busy.saturating_add(u128::from(dur_ns));
            self.record_binary_task_poll(task_id, label_id, dur_ns);
        }

        let worker = &mut self.bin_workers[chunk.tid_idx];
        worker.1 += chunk.records.len();
        worker.2 = worker.2.saturating_add(chunk_busy);
        Ok(())
    }

    fn on_summary_snapshot(&mut self, snapshot: DecodedSnapshot, meta: &mut StreamMeta) {
        self.spawn_events += snapshot.spawn_events;
        self.terminate_events += snapshot.terminate_events;
        for (tid, polls, busy_ns) in snapshot.workers {
            let worker = self.by_worker.entry(tid).or_default();
            worker.0 += polls;
            worker.1 = worker.1.saturating_add(busy_ns);
        }
        let mut newly_estimated = false;
        for task_snap in snapshot.tasks {
            let label_id = self.bin_label_map[task_snap.label_id];
            let entry = task_sketch_entry(
                &mut self.by_task,
                &mut self.default_task_label,
                &self.label_is_default,
                task_snap.task_id,
                label_id,
                self.thresholds_ns.len(),
            );
            if entry.merge_snapshot(task_snap, self.thresholds_ns) {
                newly_estimated = true;
            }
        }
        if newly_estimated && !self.long_polls_estimated {
            self.long_polls_estimated = true;
            meta.warnings.push(
                "custom long-poll threshold counts were estimated from summary-snapshot histogram buckets (use default 1ms/5ms/10ms thresholds or raw poll chunks for exact counts)"
                    .to_owned(),
            );
        }
    }

    #[inline]
    fn on_text_record(&mut self, record: ParsedLine<'_>) {
        match record {
            ParsedLine::Spawn { is_span } => {
                self.spawn_events += 1;
                if is_span {
                    self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
                }
            }
            ParsedLine::Terminate => self.terminate_events += 1,
            ParsedLine::ClockAnchor => {}
            ParsedLine::Poll {
                tid,
                start_ns,
                end_ns,
                task_id,
                label,
            } => {
                if end_ns < start_ns {
                    self.skipped_reversed_intervals += 1;
                    return;
                }
                if label.starts_with("[span] ") {
                    self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
                }
                let dur_ns = u64::try_from(end_ns - start_ns).unwrap_or(u64::MAX);
                let worker_entry = self.by_worker.entry(tid).or_default();
                worker_entry.0 += 1;
                worker_entry.1 = worker_entry.1.saturating_add(u128::from(dur_ns));

                let label_id = self.intern_label(&label);
                let entry = task_sketch_entry(
                    &mut self.by_task,
                    &mut self.default_task_label,
                    &self.label_is_default,
                    task_id,
                    label_id,
                    self.thresholds_ns.len(),
                );
                entry.record(dur_ns, self.thresholds_ns, self.min_threshold_ns);
            }
        }
    }

    #[inline]
    fn on_spawn(&mut self) {
        self.spawn_events += 1;
    }

    #[inline]
    fn on_terminate(&mut self) {
        self.terminate_events += 1;
    }
}

struct ThreadBuildState {
    tid: u64,
    blocks: Vec<PollBlock>,
    polls: Vec<CompactPoll>,
    last_start_ns: u128,
    last_end_ns: u128,
    max_end_ns: u128,
    ordered: bool,
    has_overlap: bool,
}

impl ThreadBuildState {
    fn new(tid: u64) -> Self {
        Self {
            tid,
            blocks: Vec::new(),
            polls: Vec::new(),
            last_start_ns: 0,
            last_end_ns: 0,
            max_end_ns: 0,
            ordered: true,
            has_overlap: false,
        }
    }

    #[inline]
    fn push(&mut self, start_ns: u128, dur_ns: u64, dur_enc: u32, task_idx: u32, label_id: u32) {
        let end_ns = start_ns.saturating_add(u128::from(dur_ns));
        if !self.polls.is_empty() {
            if start_ns < self.last_start_ns
                || (start_ns == self.last_start_ns && end_ns > self.last_end_ns)
            {
                self.ordered = false;
            }
            if start_ns < self.max_end_ns {
                self.has_overlap = true;
            }
        }
        let poll_idx =
            u32::try_from(self.polls.len()).expect("thread poll count exceeded u32::MAX");
        let start_offset_ns = if let Some(last) = self.blocks.last_mut()
            && last.len < MAX_BLOCK_POLLS
            && start_ns >= last.base_start_ns
            && let Ok(off) = u32::try_from(start_ns - last.base_start_ns)
        {
            last.len += 1;
            off
        } else {
            self.blocks.push(PollBlock {
                base_start_ns: start_ns,
                first_idx: poll_idx,
                len: 1,
            });
            0
        };
        self.polls.push(CompactPoll {
            start_offset_ns,
            duration_ns: dur_enc,
            task_idx,
            label_id,
        });
        self.last_start_ns = start_ns;
        self.last_end_ns = end_ns;
        if end_ns > self.max_end_ns {
            self.max_end_ns = end_ns;
        }
    }

    fn finish(mut self, long_durations: &[u64]) -> ThreadPolls {
        if self.ordered && !self.has_overlap {
            self.blocks.shrink_to_fit();
            self.polls.shrink_to_fit();
            return ThreadPolls {
                blocks: self.blocks,
                polls: self.polls,
                nested_parents: Vec::new(),
            };
        }

        let dur_of = |enc: u32| -> u64 {
            if enc & DURATION_OVERFLOW_BIT == 0 {
                u64::from(enc)
            } else {
                long_durations[(enc & !DURATION_OVERFLOW_BIT) as usize]
            }
        };

        if !self.ordered {
            let mut unpacked: Vec<(u128, u128, u32, u32, u32)> =
                Vec::with_capacity(self.polls.len());
            for block in &self.blocks {
                let first = block.first_idx as usize;
                let end = first + usize::from(block.len);
                for &iv in &self.polls[first..end] {
                    let s = block
                        .base_start_ns
                        .saturating_add(u128::from(iv.start_offset_ns));
                    let e = s.saturating_add(u128::from(dur_of(iv.duration_ns)));
                    unpacked.push((s, e, iv.duration_ns, iv.task_idx, iv.label_id));
                }
            }
            unpacked.sort_unstable_by_key(|&(s, e, _, _, _)| (s, std::cmp::Reverse(e)));

            self.blocks.clear();
            self.polls.clear();
            for (s, _, dur_enc, task_idx, label_id) in unpacked {
                let poll_idx =
                    u32::try_from(self.polls.len()).expect("thread poll count exceeded u32::MAX");
                let start_offset_ns = if let Some(last) = self.blocks.last_mut()
                    && last.len < MAX_BLOCK_POLLS
                    && s >= last.base_start_ns
                    && let Ok(off) = u32::try_from(s - last.base_start_ns)
                {
                    last.len += 1;
                    off
                } else {
                    self.blocks.push(PollBlock {
                        base_start_ns: s,
                        first_idx: poll_idx,
                        len: 1,
                    });
                    0
                };
                self.polls.push(CompactPoll {
                    start_offset_ns,
                    duration_ns: dur_enc,
                    task_idx,
                    label_id,
                });
            }
        }

        // Compute sparse nested parent links using a monotonic active-end stack (O(n)).
        let mut nested_parents: Vec<(u32, u32)> = Vec::new();
        let mut stack: Vec<(u32, u128)> = Vec::new();
        for block in &self.blocks {
            let first = block.first_idx as usize;
            let end = first + usize::from(block.len);
            for (local_i, &iv) in self.polls[first..end].iter().enumerate() {
                let idx = block.first_idx + u32::try_from(local_i).unwrap_or(0);
                let s = block
                    .base_start_ns
                    .saturating_add(u128::from(iv.start_offset_ns));
                let e = s.saturating_add(u128::from(dur_of(iv.duration_ns)));
                while let Some(&(_, top_end)) = stack.last() {
                    if top_end > e {
                        break;
                    }
                    stack.pop();
                }
                if let Some(&(parent_idx, _)) = stack.last() {
                    nested_parents.push((idx, parent_idx));
                }
                stack.push((idx, e));
            }
        }

        self.blocks.shrink_to_fit();
        self.polls.shrink_to_fit();
        nested_parents.shrink_to_fit();
        ThreadPolls {
            blocks: self.blocks,
            polls: self.polls,
            nested_parents,
        }
    }
}

struct IndexBuilder {
    tid_lists: Vec<ThreadBuildState>,
    tid_to_slot: FxHashMap<u64, usize>,
    bin_tid_to_slot: Vec<usize>,
    bin_label_map: Vec<u32>,
    last_tid: u64,
    last_tid_slot: usize,
    interner: LabelInterner,
    task_interner: TaskIdInterner,
    long_durations: Vec<u64>,
    intervals_loaded: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
    saw_summary_snapshot: bool,
    provenance_flags: u8,
}

impl IndexBuilder {
    fn new() -> Self {
        Self {
            tid_lists: Vec::new(),
            tid_to_slot: FxHashMap::default(),
            bin_tid_to_slot: Vec::new(),
            bin_label_map: Vec::new(),
            last_tid: u64::MAX,
            last_tid_slot: usize::MAX,
            interner: LabelInterner::new(),
            task_interner: TaskIdInterner::new(),
            long_durations: Vec::new(),
            intervals_loaded: 0,
            spawn_events: 0,
            terminate_events: 0,
            skipped_reversed_intervals: 0,
            saw_summary_snapshot: false,
            provenance_flags: 0,
        }
    }

    #[inline]
    fn slot_for_tid(&mut self, tid: u64) -> usize {
        if self.last_tid_slot != usize::MAX && self.last_tid == tid {
            return self.last_tid_slot;
        }
        let slot = *self.tid_to_slot.entry(tid).or_insert_with(|| {
            let idx = self.tid_lists.len();
            self.tid_lists.push(ThreadBuildState::new(tid));
            idx
        });
        self.last_tid = tid;
        self.last_tid_slot = slot;
        slot
    }

    #[inline]
    fn encode_duration(&mut self, dur_ns: u64) -> u32 {
        if dur_ns < u64::from(DURATION_OVERFLOW_BIT) {
            #[allow(clippy::cast_possible_truncation)]
            let d32 = dur_ns as u32;
            d32
        } else {
            let idx =
                u32::try_from(self.long_durations.len()).expect("long duration count exceeded u31");
            assert!(idx < DURATION_OVERFLOW_BIT, "long duration overflow");
            self.long_durations.push(dur_ns);
            DURATION_OVERFLOW_BIT | idx
        }
    }

    fn finish(self, meta: StreamMeta) -> TaskStitchIndex {
        let long_durations = self.long_durations;
        let mut by_tid = FxHashMap::with_capacity_and_hasher(self.tid_lists.len(), FxBuildHasher);
        for tb in self.tid_lists {
            if tb.polls.is_empty() {
                continue;
            }
            let tid = tb.tid;
            by_tid.insert(tid, tb.finish(&long_durations));
        }

        TaskStitchIndex {
            by_tid,
            labels: self.interner.into_labels(),
            task_ids: self.task_interner.into_task_ids(),
            long_durations,
            intervals_loaded: self.intervals_loaded,
            spawn_events: self.spawn_events,
            terminate_events: self.terminate_events,
            skipped_reversed_intervals: self.skipped_reversed_intervals,
            truncated_tail_dropped: meta.truncated_tail_dropped,
            provenance_flags: meta.provenance_flags | self.provenance_flags,
            warnings: meta.warnings,
        }
    }
}

impl StitchSink for IndexBuilder {
    fn define_binary_label(&mut self, label: &str) {
        let id = self.interner.intern(label);
        self.bin_label_map.push(id);
    }

    fn define_binary_tid(&mut self, tid: u64) {
        let slot = self.slot_for_tid(tid);
        self.bin_tid_to_slot.push(slot);
    }

    #[inline]
    fn on_binary_poll(
        &mut self,
        tid_idx: Option<usize>,
        tid: u64,
        start_ns: u128,
        dur_ns: u64,
        task_id: u64,
        bin_label_id: usize,
    ) {
        let label_id = self.bin_label_map[bin_label_id];
        let slot = match tid_idx {
            Some(idx) => self.bin_tid_to_slot[idx],
            None => self.slot_for_tid(tid),
        };
        let dur_enc = self.encode_duration(dur_ns);
        let task_idx = self.task_interner.intern(task_id);
        self.tid_lists[slot].push(start_ns, dur_ns, dur_enc, task_idx, label_id);
        self.intervals_loaded += 1;
    }

    fn on_binary_poll_chunk_16(&mut self, chunk: &PollChunk16<'_>) -> io::Result<()> {
        let slot = self.bin_tid_to_slot[chunk.tid_idx];
        let count = chunk.records.len();
        self.tid_lists[slot].polls.reserve(count);
        let unity = chunk.header.tick_numer == chunk.header.tick_denom;

        for (i, rec) in chunk.records.iter().enumerate() {
            let start_off_ticks = u64::from(le_u32(&rec[0..4]));
            let dur_ticks = u64::from(le_u32(&rec[4..8]));
            let task_id = u64::from(le_u32(&rec[8..12]));
            let bin_label_id = le_u32(&rec[12..16]) as usize;
            if bin_label_id >= chunk.label_count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "HSTL chunk poll references undefined label_id {bin_label_id} at offset {}",
                        chunk.offset + (i * 16) as u64
                    ),
                ));
            }
            let total_ticks = chunk.chunk_base_ticks.saturating_add(start_off_ticks);
            let (start_ns, dur_ns) = if unity {
                (
                    chunk
                        .header
                        .base_unix_ns
                        .saturating_add(u128::from(total_ticks)),
                    dur_ticks,
                )
            } else {
                (
                    chunk
                        .header
                        .base_unix_ns
                        .saturating_add(chunk.header.ticks_to_ns_u128(total_ticks)),
                    chunk.header.ticks_to_ns_u64(dur_ticks),
                )
            };
            let label_id = self.bin_label_map[bin_label_id];
            let dur_enc = self.encode_duration(dur_ns);
            let task_idx = self.task_interner.intern(task_id);
            self.tid_lists[slot].push(start_ns, dur_ns, dur_enc, task_idx, label_id);
        }
        self.intervals_loaded += count;
        Ok(())
    }

    fn on_summary_snapshot(&mut self, snapshot: DecodedSnapshot, meta: &mut StreamMeta) {
        self.spawn_events += snapshot.spawn_events;
        self.terminate_events += snapshot.terminate_events;
        if !self.saw_summary_snapshot {
            self.saw_summary_snapshot = true;
            meta.warnings.push(
                "HSTL file contains summary snapshots without per-poll intervals; use analyze_stitch_log_path"
                    .to_owned(),
            );
        }
    }

    #[inline]
    fn on_text_record(&mut self, record: ParsedLine<'_>) {
        match record {
            ParsedLine::Spawn { is_span } => {
                self.spawn_events += 1;
                if is_span {
                    self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
                }
            }
            ParsedLine::Terminate => self.terminate_events += 1,
            ParsedLine::ClockAnchor => {}
            ParsedLine::Poll {
                tid,
                start_ns,
                end_ns,
                task_id,
                label,
            } => {
                if end_ns < start_ns {
                    self.skipped_reversed_intervals += 1;
                    return;
                }
                if label.starts_with("[span] ") {
                    self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
                }
                let dur_ns = u64::try_from(end_ns - start_ns).unwrap_or(u64::MAX);
                let label_id = self.interner.intern(&label);
                let slot = self.slot_for_tid(tid);
                let dur_enc = self.encode_duration(dur_ns);
                let task_idx = self.task_interner.intern(task_id);
                self.tid_lists[slot].push(start_ns, dur_ns, dur_enc, task_idx, label_id);
                self.intervals_loaded += 1;
            }
        }
    }

    #[inline]
    fn on_spawn(&mut self) {
        self.spawn_events += 1;
    }

    #[inline]
    fn on_terminate(&mut self) {
        self.terminate_events += 1;
    }
}

impl TaskStitchIndex {
    /// Loads poll intervals (and counts optional lifecycle records) from an `HSTL` v1/v2 binary
    /// file or legacy JSONL file emitted by `hotlap-tokio` using plain buffered `File::read`
    /// (no `mmap`). Tolerates a truncated trailing record/line (recording a warning).
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the file cannot be read or contains corrupt records.
    pub fn from_path(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut builder = IndexBuilder::new();
        let meta = stream_auto_reader(file, &mut builder)?;
        Ok(builder.finish(meta))
    }

    /// Loads poll intervals from an in-memory `HSTL` v1/v2 binary or legacy JSONL byte slice.
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the stream contains corrupt records.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let mut builder = IndexBuilder::new();
        let meta = stream_auto_reader(Cursor::new(bytes), &mut builder)?;
        Ok(builder.finish(meta))
    }

    /// Parses legacy JSONL poll interval records (and optional lifecycle records) into a sorted
    /// per-TID lookup index. Tolerates a single EOF-truncated trailing line without a newline.
    ///
    /// # Errors
    ///
    /// Returns an error if any complete non-empty line fails JSON deserialization or has an
    /// unsupported `kind`.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, String> {
        let mut builder = IndexBuilder::new();
        let meta = stream_jsonl_str(jsonl, |record| builder.on_text_record(record))?;
        Ok(builder.finish(meta))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.intervals_loaded == 0
    }

    #[must_use]
    pub fn intervals_loaded(&self) -> usize {
        self.intervals_loaded
    }

    #[must_use]
    pub fn spawn_events(&self) -> usize {
        self.spawn_events
    }

    #[must_use]
    pub fn terminate_events(&self) -> usize {
        self.terminate_events
    }

    #[must_use]
    pub fn truncated_tail_dropped(&self) -> bool {
        self.truncated_tail_dropped
    }

    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Computes overall and per-task poll latency percentiles, long-poll counts, and per-worker
    /// balance from the loaded intervals using bounded-memory hybrid sketches.
    #[must_use]
    pub fn summarize(&self, long_poll_thresholds_ns: &[u64]) -> StitchLogSummary {
        let min_threshold_ns = long_poll_thresholds_ns
            .iter()
            .copied()
            .min()
            .unwrap_or(u64::MAX);
        let label_is_default: Vec<bool> = self
            .labels
            .iter()
            .map(|l| is_default_location_label(l))
            .collect();
        let mut by_task: FxHashMap<(u64, u32), DurationSketch> = FxHashMap::default();
        let mut default_task_label: FxHashMap<u64, u32> = FxHashMap::default();
        let mut by_worker_raw: FxHashMap<u64, (usize, u128)> =
            FxHashMap::with_capacity_and_hasher(self.by_tid.len(), FxBuildHasher);

        for (&tid, tp) in &self.by_tid {
            let worker_entry = by_worker_raw.entry(tid).or_default();
            worker_entry.0 += tp.polls.len();
            let mut worker_busy = worker_entry.1;
            for &iv in &tp.polls {
                let dur_ns = self.poll_duration_ns(iv);
                worker_busy = worker_busy.saturating_add(u128::from(dur_ns));

                let task_id = self.task_ids[iv.task_idx as usize];
                let entry = task_sketch_entry(
                    &mut by_task,
                    &mut default_task_label,
                    &label_is_default,
                    task_id,
                    iv.label_id,
                    long_poll_thresholds_ns.len(),
                );
                entry.record(dur_ns, long_poll_thresholds_ns, min_threshold_ns);
            }
            worker_entry.1 = worker_busy;
        }

        let tasks = by_task.into_iter().map(|((task_id, label_id), sketch)| {
            (task_id, self.labels[label_id as usize].to_string(), sketch)
        });

        let mut provenance_flags = self.provenance_flags;
        if self.labels.iter().any(|l| l.starts_with("[span] ")) {
            provenance_flags |= HSTL_FLAG_TRACING_SPANS;
        }

        finalize_stitch_summary(
            tasks,
            by_worker_raw,
            SummaryCounts {
                spawn_events: self.spawn_events,
                terminate_events: self.terminate_events,
                skipped_reversed_intervals: self.skipped_reversed_intervals,
                long_polls_estimated: false,
            },
            long_poll_thresholds_ns,
            StreamMeta {
                truncated_tail_dropped: self.truncated_tail_dropped,
                provenance_flags,
                warnings: self.warnings.clone(),
            },
        )
    }

    /// Finds the active poll interval on `tid` containing `abs_unix_ns` using a two-level
    /// block + offset binary search over 16-byte poll entries.
    #[must_use]
    pub fn find(&self, tid: u64, abs_unix_ns: u128) -> Option<TaskPollIntervalRef<'_>> {
        let tp = self.by_tid.get(&tid)?;
        let b_pos = tp
            .blocks
            .partition_point(|b| b.base_start_ns <= abs_unix_ns);
        let block = tp.blocks[b_pos.checked_sub(1)?];
        let first = block.first_idx as usize;
        let slice = &tp.polls[first..first + usize::from(block.len)];
        let target_off = u32::try_from(abs_unix_ns - block.base_start_ns).unwrap_or(u32::MAX);
        let local_pos = slice.partition_point(|iv| iv.start_offset_ns <= target_off);
        let local_idx = local_pos.checked_sub(1)?;
        let candidate = slice[local_idx];
        let start_ns = block
            .base_start_ns
            .saturating_add(u128::from(candidate.start_offset_ns));
        let end_ns = start_ns.saturating_add(u128::from(self.poll_duration_ns(candidate)));
        if abs_unix_ns <= end_ns {
            return Some(TaskPollIntervalRef {
                tid,
                start_ns,
                end_ns,
                task_id: self.task_ids[candidate.task_idx as usize],
                label: &self.labels[candidate.label_id as usize],
            });
        }
        if tp.nested_parents.is_empty() {
            return None;
        }
        let mut poll_idx = block.first_idx + u32::try_from(local_idx).ok()?;
        while let Some(parent_idx) = tp.parent_of(poll_idx) {
            let p_block = tp.block_for_poll_idx(parent_idx);
            let p_cand = tp.polls[parent_idx as usize];
            let p_start = p_block
                .base_start_ns
                .saturating_add(u128::from(p_cand.start_offset_ns));
            let p_end = p_start.saturating_add(u128::from(self.poll_duration_ns(p_cand)));
            if abs_unix_ns <= p_end {
                return Some(TaskPollIntervalRef {
                    tid,
                    start_ns: p_start,
                    end_ns: p_end,
                    task_id: self.task_ids[p_cand.task_idx as usize],
                    label: &self.labels[p_cand.label_id as usize],
                });
            }
            poll_idx = parent_idx;
        }
        None
    }

    fn poll_for_wait(
        &self,
        tid: u64,
        start: u128,
        duration: u64,
    ) -> Option<TaskPollIntervalRef<'_>> {
        const MS: u128 = 1_000_000;
        let duration = u128::from(duration);
        let mid = start.checked_add(duration / 2)?;
        let end = start.checked_add(duration)?;
        let poll = self.find(tid, mid)?;
        (poll.end_ns - poll.start_ns >= duration
            && mid - poll.start_ns >= MS
            && poll.end_ns - mid >= MS
            && poll.start_ns.saturating_sub(start) <= MS
            && end.saturating_sub(poll.end_ns) <= MS)
            .then_some(poll)
    }
}

/// Inserts `[task] <label>` at the innermost runtime poll boundary inside an OS worker-thread stack.
#[must_use]
pub fn inject_task_frame(frames: &[String], task_label: &str) -> Vec<String> {
    let mut insert_at = frames.len();
    if let Some((idx, _)) = frames.iter().enumerate().rev().find(|(_, frame)| {
        frame.contains("rayon_core::job::")
            || frame.contains("rayon_core::registry::WorkerThread::execute")
            || frame.contains("tokio::runtime::task::raw::poll")
            || frame.contains("worker::Context::run_task")
            || frame.contains("task::harness::Harness")
            || frame.contains("task::harness::poll_future")
            || frame.contains("task::core::Core")
    }) {
        insert_at = idx + 1;
    } else if let Some((idx, _)) = frames.iter().enumerate().find(|(_, frame)| {
        frame.contains("thread::sleep")
            || frame.contains("thread::functions::sleep")
            || frame.contains("__semwait_signal")
    }) {
        insert_at = idx;
    }
    let mut out = Vec::with_capacity(frames.len() + 1);
    out.extend_from_slice(&frames[..insert_at]);
    out.push(format!("[task] {task_label}"));
    out.extend_from_slice(&frames[insert_at..]);
    out
}

/// Parses an RFC 3339 / ISO 8601 timestamp (as emitted by `xctrace export --toc` `<start-date>`)
/// into Unix epoch nanoseconds without adding an external datetime dependency.
#[must_use]
pub fn parse_iso8601_unix_ns(input: &str) -> Option<u128> {
    let trimmed = input.trim();
    let (date_part, rest) = trimmed.split_once('T')?;
    let mut date_it = date_part.split('-');
    let year: i64 = date_it.next()?.parse().ok()?;
    let month: u32 = date_it.next()?.parse().ok()?;
    let day: u32 = date_it.next()?.parse().ok()?;

    let (time_part, offset_secs): (&str, i64) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else if let Some(idx) = rest.rfind(['+', '-']) {
        let sign = if rest.as_bytes()[idx] == b'+' { 1 } else { -1 };
        let off = &rest[idx + 1..];
        let (oh, om) = off.split_once(':')?;
        let secs = oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60;
        (&rest[..idx], sign * secs)
    } else {
        (rest, 0)
    };

    let (hms, frac_ns) = if let Some((left, right)) = time_part.split_once('.') {
        let mut digits = right.chars().take(9).collect::<String>();
        while digits.len() < 9 {
            digits.push('0');
        }
        (left, digits.parse::<u128>().ok()?)
    } else {
        (time_part, 0_u128)
    };
    let mut t_it = hms.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let minute: i64 = t_it.next()?.parse().ok()?;
    let second: i64 = t_it.next()?.parse().ok()?;

    let days = days_from_civil(year, month, day)?;
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    if total_secs < 0 {
        return None;
    }
    u128::try_from(total_secs)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(frac_ns)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Extracts `<start-date>` from `xctrace export --toc` XML and converts it to Unix epoch ns.
#[must_use]
pub fn parse_xctrace_toc_start_ns(toc_xml: &str) -> Option<u128> {
    let doc = roxmltree::Document::parse(toc_xml).ok()?;
    let node = doc.descendants().find(|n| n.has_tag_name("start-date"))?;
    parse_iso8601_unix_ns(node.text()?)
}

/// Analyzes a `HOTLAP_STITCH_LOG` (`HSTL` v1/v2 binary, summary snapshot, or legacy JSONL) file
/// for poll latency tails, long-poll counts, lifecycle counts, and per-worker balance in a single
/// streaming pass with bounded per-task memory and no `mmap`.
///
/// # Errors
///
/// Returns an `io::Error` if the file cannot be read or contains corrupt non-tail records.
pub fn analyze_stitch_log_path(
    path: &Path,
    long_poll_thresholds_ns: &[u64],
) -> io::Result<StitchLogSummary> {
    let file = File::open(path)?;
    let mut acc = SummaryAccumulator::new(long_poll_thresholds_ns);
    let meta = stream_auto_reader(file, &mut acc)?;
    Ok(acc.finish(meta))
}

/// Analyzes an in-memory `HSTL` v1/v2 binary, summary snapshot, or legacy JSONL byte slice in a
/// single streaming pass.
///
/// # Errors
///
/// Returns an `io::Error` if the stream contains corrupt non-tail records.
pub fn analyze_stitch_bytes(
    bytes: &[u8],
    long_poll_thresholds_ns: &[u64],
) -> io::Result<StitchLogSummary> {
    let mut acc = SummaryAccumulator::new(long_poll_thresholds_ns);
    let meta = stream_auto_reader(Cursor::new(bytes), &mut acc)?;
    Ok(acc.finish(meta))
}

/// Analyzes legacy `HOTLAP_STITCH_LOG` JSONL text for poll latency tails, long-poll counts,
/// lifecycle counts, and per-worker balance in a single pass.
///
/// # Errors
///
/// Returns an error if any complete non-empty line fails JSON deserialization or has an
/// unsupported `kind`.
pub fn analyze_stitch_jsonl(
    jsonl: &str,
    long_poll_thresholds_ns: &[u64],
) -> Result<StitchLogSummary, String> {
    let mut acc = SummaryAccumulator::new(long_poll_thresholds_ns);
    let meta = stream_jsonl_str(jsonl, |record| acc.on_text_record(record))?;
    Ok(acc.finish(meta))
}

#[allow(clippy::struct_excessive_bools)] // Independent stream status and provenance flags.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct IntervalSweep {
    pub mixed: Option<MixedActivity>,
    pub min_start_ns: u128,
    pub max_end_ns: u128,
    pub interval_count: usize,
    pub skipped_reversed_intervals: usize,
    pub zero_duration_intervals: usize,
    pub spawn_events: usize,
    pub terminate_events: usize,
    pub distinct_workers: usize,
    pub peak_concurrency: usize,
    pub peak_interval_depth: usize,
    pub interval_busy_ns: u128,
    pub wall_union_ns: u128,
    pub idle_ns: u128,
    pub idle_windows: usize,
    pub overlap_ns: u128,
    pub same_worker_overlap_intervals: usize,
    pub same_worker_overlap_ns: u128,
    pub serial_tail_ns: u128,
    pub weighted_concurrency_ns: u128,
    pub has_summary_snapshot: bool,
    pub truncated_tail_dropped: bool,
    pub sweep_limit_hit: bool,
    pub has_instrumented_futures: bool,
    pub has_tracing_spans: bool,
    pub has_runtime_hooks: bool,
    pub has_rayon_jobs: bool,
}

/// Wall-clock unions of instrumented intervals. Activity is not CPU time.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub(super) struct MixedActivity {
    pub tokio_active_ns: u128,
    pub rayon_active_ns: u128,
    pub concurrent_ns: u128,
    pub peak_concurrent_workers: usize,
    pub peak_window_unix_ns: Option<[u128; 2]>,
    pub concurrent_windows: usize,
    pub shared_thread_ns: u128,
}

// Keep both depths per OS thread. Nested jobs in a poll on the same thread
// cannot establish competition between workers.
#[derive(Default)]
struct RuntimeDepth {
    depths: [usize; 2],
}

#[derive(Default)]
struct MixedSweep {
    active: [usize; 2],
    shared: usize,
    concurrent: bool,
    activity: MixedActivity,
}

impl MixedSweep {
    fn apply(&mut self, thread: &mut RuntimeDepth, event: SweepEvent) {
        let index = usize::from(event.rayon);
        let other = thread.depths[1 - index] > 0;
        let depth = &mut thread.depths[index];
        if event.delta > 0 {
            if *depth == 0 {
                self.active[index] += 1;
                self.shared += usize::from(other);
            }
            *depth += 1;
        } else {
            *depth -= 1;
            if *depth == 0 {
                self.active[index] -= 1;
                self.shared -= usize::from(other);
            }
        }
    }

    fn observe(&mut self, start: u128, ns: u128) {
        let [tokio, rayon] = self.active;
        let a = &mut self.activity;
        if tokio > 0 {
            a.tokio_active_ns += ns;
        }
        if rayon > 0 {
            a.rayon_active_ns += ns;
        }
        if self.shared > 0 {
            a.shared_thread_ns += ns;
        }
        let concurrent = tokio > self.shared && rayon > self.shared;
        if concurrent {
            a.concurrent_ns += ns;
            a.concurrent_windows += usize::from(!self.concurrent);
            let distinct = tokio + rayon - self.shared;
            if distinct > a.peak_concurrent_workers {
                a.peak_concurrent_workers = distinct;
                a.peak_window_unix_ns = Some([start, start + ns]);
            }
        }
        self.concurrent = concurrent;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SweepEvent {
    ts_ns: u128,
    tid_idx: u32,
    delta: i8,
    rayon: bool,
}

impl SweepEvent {
    #[inline]
    fn cmp_sweep(&self, other: &Self) -> std::cmp::Ordering {
        self.ts_ns
            .cmp(&other.ts_ns)
            .then_with(|| self.delta.cmp(&other.delta))
            .then_with(|| self.tid_idx.cmp(&other.tid_idx))
    }
}

struct IntervalSweepSink {
    rayon_labels: Vec<bool>,
    max_intervals: usize,
    sweep_intervals: usize,
    events: Vec<SweepEvent>,
    bin_tids: Vec<u64>,
    tid_to_idx: FxHashMap<u64, u32>,
    active_per_tid: Vec<u32>,
    min_start_ns: Option<u128>,
    max_end_ns: Option<u128>,
    interval_count: usize,
    skipped_reversed_intervals: usize,
    zero_duration_intervals: usize,
    spawn_events: usize,
    terminate_events: usize,
    interval_busy_ns: u128,
    has_summary_snapshot: bool,
    sweep_limit_hit: bool,
    provenance_flags: u8,
}

impl IntervalSweepSink {
    fn new(max_intervals: usize) -> Self {
        Self {
            rayon_labels: Vec::new(),
            max_intervals,
            sweep_intervals: 0,
            events: Vec::new(),
            bin_tids: Vec::new(),
            tid_to_idx: FxHashMap::default(),
            active_per_tid: Vec::new(),
            min_start_ns: None,
            max_end_ns: None,
            interval_count: 0,
            skipped_reversed_intervals: 0,
            zero_duration_intervals: 0,
            spawn_events: 0,
            terminate_events: 0,
            interval_busy_ns: 0,
            has_summary_snapshot: false,
            sweep_limit_hit: false,
            provenance_flags: 0,
        }
    }

    fn push_interval(&mut self, tid: u64, start_ns: u128, end_ns: u128, rayon: bool) {
        self.interval_count += 1;
        self.min_start_ns = Some(self.min_start_ns.map_or(start_ns, |old| old.min(start_ns)));
        self.max_end_ns = Some(self.max_end_ns.map_or(end_ns, |old| old.max(end_ns)));
        let dur_ns = end_ns.saturating_sub(start_ns);
        self.interval_busy_ns = self.interval_busy_ns.saturating_add(dur_ns);
        if dur_ns == 0 {
            self.zero_duration_intervals += 1;
            return;
        }
        if self.sweep_limit_hit {
            return;
        }
        if self.sweep_intervals >= self.max_intervals {
            self.sweep_limit_hit = true;
            self.events.clear();
            self.events.shrink_to_fit();
            self.tid_to_idx.clear();
            self.tid_to_idx.shrink_to_fit();
            self.active_per_tid.clear();
            self.active_per_tid.shrink_to_fit();
            return;
        }
        let next_idx =
            u32::try_from(self.active_per_tid.len()).expect("sweep worker count exceeded u32::MAX");
        let tid_idx = *self.tid_to_idx.entry(tid).or_insert_with(|| {
            self.active_per_tid.push(0);
            next_idx
        });
        self.events.push(SweepEvent {
            ts_ns: start_ns,
            tid_idx,
            rayon,
            delta: 1,
        });
        self.events.push(SweepEvent {
            ts_ns: end_ns,
            tid_idx,
            rayon,
            delta: -1,
        });
        self.sweep_intervals += 1;
    }

    fn summary(&self, meta: &StreamMeta) -> IntervalSweep {
        let flags = self.provenance_flags | meta.provenance_flags;
        let has_rayon_jobs = flags & HSTL_FLAG_RAYON_JOBS != 0;
        let has_runtime_hooks =
            flags & HSTL_FLAG_RUNTIME_HOOKS != 0 || (self.spawn_events > 0 && !has_rayon_jobs);
        IntervalSweep {
            min_start_ns: self.min_start_ns.unwrap_or(0),
            max_end_ns: self.max_end_ns.unwrap_or(0),
            interval_count: self.interval_count,
            skipped_reversed_intervals: self.skipped_reversed_intervals,
            zero_duration_intervals: self.zero_duration_intervals,
            spawn_events: self.spawn_events,
            terminate_events: self.terminate_events,
            distinct_workers: self.active_per_tid.len(),
            interval_busy_ns: self.interval_busy_ns,
            has_summary_snapshot: self.has_summary_snapshot,
            truncated_tail_dropped: meta.truncated_tail_dropped,
            sweep_limit_hit: self.sweep_limit_hit,
            has_instrumented_futures: flags & HSTL_FLAG_INSTRUMENTED_FUTURES != 0,
            has_tracing_spans: flags & HSTL_FLAG_TRACING_SPANS != 0,
            has_runtime_hooks,
            has_rayon_jobs,
            ..IntervalSweep::default()
        }
    }

    fn finish(mut self, meta: &StreamMeta) -> IntervalSweep {
        let mut sweep = self.summary(meta);
        if self.sweep_limit_hit || self.events.is_empty() {
            return sweep;
        }

        self.events.sort_unstable_by(SweepEvent::cmp_sweep);
        sweep.min_start_ns = self.events[0].ts_ns;
        sweep.max_end_ns = self.events[self.events.len() - 1].ts_ns;
        let mut prev_ts = sweep.min_start_ns;
        let mut active_workers = 0_usize;
        let mut active_intervals = 0_usize;
        let mut nested_tids = 0_usize;
        let mut in_idle = false;

        let typed = self.rayon_labels.contains(&true)
            && (sweep.has_runtime_hooks || sweep.has_instrumented_futures)
            && !sweep.has_summary_snapshot
            && !sweep.truncated_tail_dropped
            && sweep.spawn_events == sweep.terminate_events
            && !sweep.has_tracing_spans
            && sweep.skipped_reversed_intervals == 0;
        let mut depths: Vec<_> = (0..if typed { sweep.distinct_workers } else { 0 })
            .map(|_| RuntimeDepth::default())
            .collect();
        let mut mixed = MixedSweep::default();
        for ev in self.events {
            let seg = ev.ts_ns.saturating_sub(prev_ts);
            if seg > 0 {
                if typed {
                    mixed.observe(prev_ts, seg);
                }
                if nested_tids > 0 {
                    sweep.same_worker_overlap_ns = sweep.same_worker_overlap_ns.saturating_add(seg);
                }
                if active_workers == 0 {
                    sweep.idle_ns = sweep.idle_ns.saturating_add(seg);
                    if !in_idle {
                        sweep.idle_windows += 1;
                        in_idle = true;
                    }
                    sweep.serial_tail_ns = 0;
                } else {
                    in_idle = false;
                    sweep.wall_union_ns = sweep.wall_union_ns.saturating_add(seg);
                    sweep.weighted_concurrency_ns = sweep
                        .weighted_concurrency_ns
                        .saturating_add(seg.saturating_mul(active_workers as u128));
                    if active_workers >= 2 {
                        sweep.overlap_ns = sweep.overlap_ns.saturating_add(seg);
                    }
                    if active_workers == 1 {
                        sweep.serial_tail_ns = sweep.serial_tail_ns.saturating_add(seg);
                    } else {
                        sweep.serial_tail_ns = 0;
                    }
                }
                prev_ts = ev.ts_ns;
            }

            if typed {
                mixed.apply(&mut depths[ev.tid_idx as usize], ev);
            }
            let count = &mut self.active_per_tid[ev.tid_idx as usize];
            if ev.delta > 0 {
                if *count == 0 {
                    active_workers += 1;
                } else {
                    sweep.same_worker_overlap_intervals += 1;
                    if *count == 1 {
                        nested_tids += 1;
                    }
                }
                *count += 1;
                active_intervals += 1;
                sweep.peak_concurrency = sweep.peak_concurrency.max(active_workers);
                sweep.peak_interval_depth = sweep.peak_interval_depth.max(active_intervals);
            } else {
                *count -= 1;
                active_intervals -= 1;
                if *count == 1 {
                    nested_tids -= 1;
                } else if *count == 0 {
                    active_workers -= 1;
                }
            }
        }
        sweep.mixed = typed.then_some(mixed.activity);
        sweep
    }
}

impl StitchSink for IntervalSweepSink {
    fn define_rayon_label(&mut self, _: &str) {
        self.rayon_labels.push(true);
    }

    fn define_binary_label(&mut self, label: &str) {
        self.rayon_labels.push(false);
        if label.starts_with("[span] ") {
            self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
        }
    }

    fn define_binary_tid(&mut self, tid: u64) {
        self.bin_tids.push(tid);
    }

    #[inline]
    fn on_binary_poll(
        &mut self,
        _tid_idx: Option<usize>,
        tid: u64,
        start_ns: u128,
        dur_ns: u64,
        _task_id: u64,
        bin_label_id: usize,
    ) {
        self.push_interval(
            tid,
            start_ns,
            start_ns.saturating_add(u128::from(dur_ns)),
            self.rayon_labels[bin_label_id],
        );
    }

    fn on_binary_poll_chunk_16(&mut self, chunk: &PollChunk16<'_>) -> io::Result<()> {
        let tid = self.bin_tids[chunk.tid_idx];
        let unity = chunk.header.tick_numer == chunk.header.tick_denom;
        for (i, rec) in chunk.records.iter().enumerate() {
            let start_off_ticks = u64::from(le_u32(&rec[0..4]));
            let dur_ticks = u64::from(le_u32(&rec[4..8]));
            let bin_label_id = le_u32(&rec[12..16]) as usize;
            if bin_label_id >= chunk.label_count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "HSTL chunk poll references undefined label_id {bin_label_id} at offset {}",
                        chunk.offset + (i * 16) as u64
                    ),
                ));
            }
            let total_ticks = chunk.chunk_base_ticks.saturating_add(start_off_ticks);
            let (start_ns, dur_ns) = if unity {
                (
                    chunk
                        .header
                        .base_unix_ns
                        .saturating_add(u128::from(total_ticks)),
                    dur_ticks,
                )
            } else {
                (
                    chunk
                        .header
                        .base_unix_ns
                        .saturating_add(chunk.header.ticks_to_ns_u128(total_ticks)),
                    chunk.header.ticks_to_ns_u64(dur_ticks),
                )
            };
            self.push_interval(
                tid,
                start_ns,
                start_ns.saturating_add(u128::from(dur_ns)),
                self.rayon_labels[bin_label_id],
            );
        }
        Ok(())
    }

    fn on_summary_snapshot(&mut self, snapshot: DecodedSnapshot, _meta: &mut StreamMeta) {
        self.has_summary_snapshot = true;
        self.spawn_events = self.spawn_events.saturating_add(snapshot.spawn_events);
        self.terminate_events = self
            .terminate_events
            .saturating_add(snapshot.terminate_events);
    }

    #[inline]
    fn on_text_record(&mut self, record: ParsedLine<'_>) {
        match record {
            ParsedLine::Spawn { is_span } => {
                self.spawn_events += 1;
                if is_span {
                    self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
                }
            }
            ParsedLine::Terminate => self.terminate_events += 1,
            ParsedLine::ClockAnchor => {}
            ParsedLine::Poll {
                tid,
                start_ns,
                end_ns,
                label,
                ..
            } => {
                if end_ns < start_ns {
                    self.skipped_reversed_intervals += 1;
                    return;
                }
                if label.starts_with("[span] ") {
                    self.provenance_flags |= HSTL_FLAG_TRACING_SPANS;
                }
                self.push_interval(tid, start_ns, end_ns, false);
            }
        }
    }

    #[inline]
    fn on_spawn(&mut self) {
        self.spawn_events += 1;
    }

    #[inline]
    fn on_terminate(&mut self) {
        self.terminate_events += 1;
    }
}

fn sweep_stitch_reader<R: Read>(reader: R, max_intervals: usize) -> io::Result<IntervalSweep> {
    let mut sink = IntervalSweepSink::new(max_intervals);
    let meta = stream_auto_reader(reader, &mut sink)?;
    Ok(sink.finish(&meta))
}

/// Sweeps raw poll/job intervals from a stitch log file with a bounded endpoint cap.
///
/// Reuses `stream_auto_reader` without duplicating binary or JSONL decoding. When raw intervals
/// exceed `MAX_PARALLELISM_SWEEP_INTERVALS`, buffered endpoints are dropped and `sweep_limit_hit`
/// is set rather than allocating an unbounded event array.
///
/// # Errors
///
/// Returns an `io::Error` if the file cannot be read or contains corrupt non-tail records.
pub(super) fn sweep_stitch_log_path(path: &Path) -> io::Result<IntervalSweep> {
    sweep_stitch_reader(File::open(path)?, MAX_PARALLELISM_SWEEP_INTERVALS)
}

/// Stitches `hotlap-tokio` poll intervals into `xctrace` System Trace `Blocked` intervals,
/// demangling Rust and C++ symbols in-process with `addr2line::demangle_auto`.
///
/// # Errors
///
/// Returns an error if the target PID is missing or the scheduler exports are invalid.
pub fn stitch_xctrace_trace(
    trace_start_unix_ns: u128,
    thread_state_xml: &str,
    switch_sample_xml: &str,
    index: &TaskStitchIndex,
    target_pid: Option<u32>,
) -> Result<(String, StitchStats), String> {
    let pid = target_pid.ok_or("missing xctrace target PID")?;
    let mut folded = BTreeMap::<String, u64>::new();
    let mut stats = StitchStats {
        intervals_loaded: index.intervals_loaded(),
        truncated_tail_dropped: index.truncated_tail_dropped(),
        ..StitchStats::default()
    };
    let (scheduler, _) = crate::parsers::xctrace::visit_blocked_stacks(
        thread_state_xml,
        switch_sample_xml,
        pid,
        |interval, name, outcome| {
            let tid = interval.tid;
            let dur = interval.duration_ns;
            if dur == 0 {
                return Ok(());
            }
            let mut key = format!("{} (tid:{tid});", crate::folded::escape_frame(name));
            let start = trace_start_unix_ns.saturating_add(u128::from(interval.start_ns));
            if let Ok(stack) = outcome
                && let Some(poll) = index.poll_for_wait(tid, start, dur)
            {
                let frames = stack.split(';').map(str::to_owned).collect::<Vec<_>>();
                let label = crate::folded::task_frame(poll.label);
                key.push_str(&inject_task_frame(&frames, &label).join(";"));
                stats.stitched_ns += dur;
                stats.matched_samples += 1;
            } else {
                key.push_str(outcome.unwrap_or_else(|label| label));
            }
            *folded.entry(key).or_default() += dur;
            Ok(())
        },
    )?;
    stats.total_blocked_ns = scheduler.total_blocked_ns;

    let mut out = String::new();
    for (stack, weight) in folded {
        use std::fmt::Write as _;
        let _ = writeln!(out, "{stack} {weight}");
    }
    Ok((out, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hstl_v1_header(base_unix_ns: u128) -> Vec<u8> {
        let mut out = vec![0_u8; HSTL_V1_HEADER_LEN];
        out[0..4].copy_from_slice(HSTL_MAGIC);
        out[4] = HSTL_V1_VERSION;
        out[8..24].copy_from_slice(&base_unix_ns.to_le_bytes());
        out
    }

    fn hstl_v2_header(base_unix_ns: u128, numer: u32, denom: u32) -> Vec<u8> {
        let mut out = vec![0_u8; HSTL_V2_HEADER_LEN];
        out[0..4].copy_from_slice(HSTL_MAGIC);
        out[4] = HSTL_V2_VERSION;
        out[8..24].copy_from_slice(&base_unix_ns.to_le_bytes());
        out[24..28].copy_from_slice(&numer.to_le_bytes());
        out[28..32].copy_from_slice(&denom.to_le_bytes());
        out
    }

    fn push_hstl_label(out: &mut Vec<u8>, id: u32, text: &str) {
        out.push(TAG_LABEL_DEF);
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&u16::try_from(text.len()).unwrap().to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }

    fn push_hstl_tid(out: &mut Vec<u8>, idx: u16, tid: u64) {
        out.push(TAG_TID_DEF);
        out.extend_from_slice(&idx.to_le_bytes());
        out.extend_from_slice(&tid.to_le_bytes());
    }

    fn push_hstl_poll_compact(
        out: &mut Vec<u8>,
        tid_idx: u16,
        label_id: u32,
        dur_ns: u32,
        task_id: u32,
        start_delta_ns: u64,
    ) {
        out.push(TAG_POLL_COMPACT);
        out.push(0);
        out.extend_from_slice(&tid_idx.to_le_bytes());
        out.extend_from_slice(&label_id.to_le_bytes());
        out.extend_from_slice(&dur_ns.to_le_bytes());
        out.extend_from_slice(&task_id.to_le_bytes());
        out.extend_from_slice(&start_delta_ns.to_le_bytes());
    }

    fn push_hstl_poll_chunk_16(
        out: &mut Vec<u8>,
        tid_idx: u16,
        chunk_base_ticks: u64,
        polls: &[(u32, u32, u32, u32)],
    ) {
        out.push(TAG_POLL_CHUNK_16);
        out.push(0);
        out.extend_from_slice(&tid_idx.to_le_bytes());
        out.extend_from_slice(&u32::try_from(polls.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&chunk_base_ticks.to_le_bytes());
        for &(start_off, dur_ticks, task_id, label_id) in polls {
            out.extend_from_slice(&start_off.to_le_bytes());
            out.extend_from_slice(&dur_ticks.to_le_bytes());
            out.extend_from_slice(&task_id.to_le_bytes());
            out.extend_from_slice(&label_id.to_le_bytes());
        }
    }

    fn push_hstl_poll_wide(
        out: &mut Vec<u8>,
        label_id: u32,
        tid: u64,
        task_id: u64,
        start_ns: u128,
        dur_ns: u64,
    ) {
        out.push(TAG_POLL_WIDE);
        out.extend_from_slice(&label_id.to_le_bytes());
        out.extend_from_slice(&tid.to_le_bytes());
        out.extend_from_slice(&task_id.to_le_bytes());
        out.extend_from_slice(&start_ns.to_le_bytes());
        out.extend_from_slice(&dur_ns.to_le_bytes());
    }

    fn push_hstl_spawn(out: &mut Vec<u8>, label_id: u32, tid: u64, task_id: u64, ts_ns: u128) {
        out.push(TAG_SPAWN);
        out.extend_from_slice(&label_id.to_le_bytes());
        out.extend_from_slice(&tid.to_le_bytes());
        out.extend_from_slice(&task_id.to_le_bytes());
        out.extend_from_slice(&ts_ns.to_le_bytes());
    }

    fn push_hstl_terminate(out: &mut Vec<u8>, tid: u64, task_id: u64, ts_ns: u128) {
        out.push(TAG_TERMINATE);
        out.extend_from_slice(&tid.to_le_bytes());
        out.extend_from_slice(&task_id.to_le_bytes());
        out.extend_from_slice(&ts_ns.to_le_bytes());
    }

    #[test]
    fn parses_iso8601_offsets_and_utc() {
        let utc = parse_iso8601_unix_ns("2026-12-20T22:36:20.439Z").unwrap();
        let tz = parse_iso8601_unix_ns("2026-12-20T15:36:20.439-07:00").unwrap();
        assert_eq!(utc, tz);
    }

    #[test]
    fn index_finds_active_interval_by_tid_and_timestamp() {
        let jsonl = r#"{"tid":42,"start_ns":100,"end_ns":200,"task_id":7,"label":"db_query"}
{"tid":42,"start_ns":250,"end_ns":400,"task_id":8,"label":"http_write"}
"#;
        let index = TaskStitchIndex::from_jsonl(jsonl).unwrap();
        assert_eq!(index.intervals_loaded(), 2);
        assert_eq!(index.find(42, 150).unwrap().label, "db_query");
        assert!(index.find(42, 225).is_none());
        assert_eq!(index.find(42, 400).unwrap().label, "http_write");
        assert!(index.find(99, 150).is_none());
    }

    #[test]
    fn hstl_v2_chunks_timebase_scaling_and_mid_chunk_truncation() {
        // Apple Silicon timebase: 125 / 3 ns per tick (3 ticks = 125 ns).
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v2_header(base, 125, 3);
        push_hstl_label(&mut buf, 0, "worker_job");
        push_hstl_tid(&mut buf, 0, 77);
        push_hstl_poll_chunk_16(
            &mut buf,
            0,
            30,
            &[
                (0, 24, 1, 0),      // start=base+1250ns, dur=1000ns
                (60, 24_000, 1, 0), // start=base+3750ns, dur=1_000_000ns
                (30_000, 48, 2, 0), // start=base+1_251_250ns, dur=2000ns
            ],
        );

        let index = TaskStitchIndex::from_bytes(&buf).unwrap();
        assert_eq!(index.intervals_loaded(), 3);
        assert!(!index.truncated_tail_dropped());
        let p0 = index.find(77, base + 1_500).unwrap();
        assert_eq!(p0.start_ns, base + 1_250);
        assert_eq!(p0.end_ns, base + 2_250);
        assert_eq!(p0.task_id, 1);
        let p1 = index.find(77, base + 500_000).unwrap();
        assert_eq!(p1.end_ns - p1.start_ns, 1_000_000);
        let p2 = index.find(77, base + 1_252_000).unwrap();
        assert_eq!(p2.task_id, 2);

        let sum = analyze_stitch_bytes(&buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert_eq!(sum, index.summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS));
        assert_eq!(sum.overall.count, 3);
        assert_eq!(sum.overall.long_polls[&1_000_000], 1);

        // Truncating 5 bytes off the 3rd poll preserves the first 2 complete polls cleanly!
        let mid_cut = &buf[..buf.len() - 5];
        let cut_idx = TaskStitchIndex::from_bytes(mid_cut).unwrap();
        assert_eq!(cut_idx.intervals_loaded(), 2);
        assert!(cut_idx.truncated_tail_dropped());
        let cut_sum = analyze_stitch_bytes(mid_cut, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert_eq!(cut_sum.overall.count, 2);
        assert!(cut_sum.truncated_tail_dropped);
    }

    #[test]
    fn hstl_v2_summary_snapshot_roundtrip_and_additive_merge() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v2_header(base, 1, 1);
        push_hstl_label(&mut buf, 0, "fast_task");
        push_hstl_label(&mut buf, 1, "slow_task");

        // Build two additive summary snapshots (exact for fast_task, sparse hist for slow_task).
        for round in 0..2_u8 {
            let mut payload = Vec::new();
            payload.extend_from_slice(&1_u64.to_le_bytes()); // spawn
            payload.extend_from_slice(&1_u64.to_le_bytes()); // terminate
            payload.extend_from_slice(&1_u32.to_le_bytes()); // 1 worker
            payload.extend_from_slice(&42_u64.to_le_bytes());
            payload.extend_from_slice(&102_u64.to_le_bytes());
            payload.extend_from_slice(&500_030_000_u128.to_le_bytes());

            payload.extend_from_slice(&2_u32.to_le_bytes()); // 2 tasks
            // Task 1: Exact mode (2 polls: 10_000 ns, 20_000 ns)
            payload.extend_from_slice(&1_u64.to_le_bytes());
            payload.extend_from_slice(&0_u32.to_le_bytes());
            payload.extend_from_slice(&2_u64.to_le_bytes());
            payload.extend_from_slice(&30_000_u128.to_le_bytes());
            payload.extend_from_slice(&10_000_u64.to_le_bytes());
            payload.extend_from_slice(&20_000_u64.to_le_bytes());
            payload.extend_from_slice(&0_u64.to_le_bytes());
            payload.extend_from_slice(&0_u64.to_le_bytes());
            payload.extend_from_slice(&0_u64.to_le_bytes());
            payload.push(0); // exact
            payload.extend_from_slice(&2_u16.to_le_bytes());
            payload.extend_from_slice(&10_000_u32.to_le_bytes());
            payload.extend_from_slice(&20_000_u32.to_le_bytes());
            payload.extend_from_slice(&0_u16.to_le_bytes());

            // Task 2: SparseHist mode (100 polls at 5_000_000 ns)
            let b5ms = u16::try_from(hist_bucket_index(5_000_000)).unwrap();
            payload.extend_from_slice(&2_u64.to_le_bytes());
            payload.extend_from_slice(&1_u32.to_le_bytes());
            payload.extend_from_slice(&100_u64.to_le_bytes());
            payload.extend_from_slice(&500_000_000_u128.to_le_bytes());
            payload.extend_from_slice(&5_000_000_u64.to_le_bytes());
            payload.extend_from_slice(&5_000_000_u64.to_le_bytes());
            payload.extend_from_slice(&100_u64.to_le_bytes()); // >=1ms
            payload.extend_from_slice(&100_u64.to_le_bytes()); // >=5ms
            payload.extend_from_slice(&0_u64.to_le_bytes()); // >=10ms
            payload.push(1); // sparse hist
            payload.extend_from_slice(&1_u16.to_le_bytes());
            payload.extend_from_slice(&b5ms.to_le_bytes());
            payload.extend_from_slice(&100_u32.to_le_bytes());

            buf.push(TAG_SUMMARY_SNAPSHOT);
            buf.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(&payload);
            let _ = round;
        }

        let summary = analyze_stitch_bytes(&buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert_eq!(summary.spawn_events, 2);
        assert_eq!(summary.terminate_events, 2);
        assert_eq!(summary.overall.count, 204);
        assert_eq!(summary.overall.max_ns, 5_000_000);
        assert_eq!(summary.overall.long_polls[&1_000_000], 200);
        assert_eq!(summary.overall.long_polls[&5_000_000], 200);
        assert_eq!(summary.overall.long_polls[&10_000_000], 0);
        assert_eq!(summary.workers[0].tid, 42);
        assert_eq!(summary.workers[0].poll_count, 204);

        let idx = TaskStitchIndex::from_bytes(&buf).unwrap();
        assert!(idx.is_empty());
        assert_eq!(idx.warnings().len(), 1);
    }

    #[test]
    fn hstl_binary_roundtrip_wide_overflow_lifecycle_and_truncation() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v1_header(base);
        push_hstl_label(&mut buf, 0, "src/app.rs:12:5");
        push_hstl_label(&mut buf, 1, "db_query");
        push_hstl_tid(&mut buf, 0, 42);
        push_hstl_tid(&mut buf, 1, 99);
        push_hstl_spawn(&mut buf, 0, 42, 7, base + 5);
        push_hstl_poll_compact(&mut buf, 0, 0, 100, 7, 10);
        push_hstl_poll_compact(&mut buf, 0, 1, 2_000_000, 7, 500);
        let wide_dur = 5_000_000_000_u64;
        let wide_task = (1_u64 << 40) + 9;
        push_hstl_poll_wide(&mut buf, 1, 99, wide_task, base + 1_000_000, wide_dur);
        push_hstl_terminate(&mut buf, 42, 7, base + 9_000_000);

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &buf).unwrap();

        let index = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(index.intervals_loaded(), 3);
        assert_eq!(index.spawn_events(), 1);
        assert_eq!(index.terminate_events(), 1);
        assert!(!index.truncated_tail_dropped());
        assert_eq!(index.find(42, base + 50).unwrap().label, "src/app.rs:12:5");
        assert_eq!(index.find(42, base + 1_000).unwrap().label, "db_query");
        let wide = index.find(99, base + 3_000_000_000).unwrap();
        assert_eq!(wide.task_id, wide_task);
        assert_eq!(wide.end_ns - wide.start_ns, u128::from(wide_dur));

        let streamed =
            analyze_stitch_log_path(file.path(), &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let indexed = index.summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(streamed, indexed);
        assert_eq!(streamed.overall.count, 3);
        assert_eq!(streamed.overall.max_ns, wide_dur);
        assert_eq!(streamed.overall.long_polls[&1_000_000], 2);
        assert_eq!(streamed.overall.long_polls[&10_000_000], 1);
        assert_eq!(streamed.by_task[0].task_id, wide_task);
        assert_eq!(streamed.by_task[1].task_id, 7);
        assert_eq!(streamed.by_task[1].label, "db_query");

        for cut in 1..33 {
            let truncated = &buf[..buf.len() - cut];
            let idx = TaskStitchIndex::from_bytes(truncated).unwrap();
            assert_eq!(idx.intervals_loaded(), 3, "cut={cut}");
            assert_eq!(idx.terminate_events(), 0, "cut={cut}");
            assert!(idx.truncated_tail_dropped(), "cut={cut}");
            let sum = analyze_stitch_bytes(truncated, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
            assert_eq!(sum.overall.count, 3, "cut={cut}");
            assert!(sum.truncated_tail_dropped, "cut={cut}");
        }

        let short_hdr = TaskStitchIndex::from_bytes(&buf[..10]).unwrap();
        assert!(short_hdr.is_empty());
        assert!(short_hdr.truncated_tail_dropped());

        let mut corrupt = buf.clone();
        corrupt.push(0x7f);
        assert!(TaskStitchIndex::from_bytes(&corrupt).is_err());
    }

    #[test]
    fn duration_sketch_spills_to_bounded_histogram_with_tight_accuracy_and_exact_counts() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v1_header(base);
        push_hstl_label(&mut buf, 0, "worker");
        push_hstl_tid(&mut buf, 0, 1);
        for i in 1..=20_000_u32 {
            let task_id = if i % 2 == 0 { 1 } else { 2 };
            let dur_ns = i * 1_000;
            push_hstl_poll_compact(&mut buf, 0, 0, dur_ns, task_id, u64::from(i) * 25_000_000);
        }

        let streamed = analyze_stitch_bytes(&buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let indexed = TaskStitchIndex::from_bytes(&buf)
            .unwrap()
            .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(streamed, indexed);

        assert_eq!(streamed.overall.count, 20_000);
        let expected_busy: u128 = (1..=20_000_u128).map(|i| i * 1_000).sum();
        assert_eq!(streamed.overall.total_busy_ns, expected_busy);
        assert_eq!(streamed.overall.max_ns, 20_000_000);
        assert_eq!(streamed.overall.long_polls[&1_000_000], 19_001);
        assert_eq!(streamed.overall.long_polls[&5_000_000], 15_001);
        assert_eq!(streamed.overall.long_polls[&10_000_000], 10_001);

        let assert_close = |actual: u64, expected: u64, name: &str| {
            let diff = actual.abs_diff(expected);
            assert!(
                diff * 100 <= expected * 2,
                "{name}: actual={actual} expected={expected} (diff={diff})"
            );
        };
        assert_close(streamed.overall.p50_ns, 10_000_000, "p50");
        assert_close(streamed.overall.p95_ns, 19_000_000, "p95");
        assert_close(streamed.overall.p99_ns, 19_800_000, "p99");
        assert_close(streamed.overall.p99_9_ns, 19_980_000, "p99.9");
        assert!(streamed.overall.p50_ns <= streamed.overall.p95_ns);
        assert!(streamed.overall.p95_ns <= streamed.overall.p99_ns);
        assert!(streamed.overall.p99_ns <= streamed.overall.p99_9_ns);
        assert!(streamed.overall.p99_9_ns <= streamed.overall.max_ns);
    }

    #[test]
    fn compact_poll_handles_wide_start_and_long_duration_sidecars_losslessly() {
        let huge_start = u128::MAX - 10_000;
        let long_dur = 5_000_000_000_u64;
        let jsonl = format!(
            concat!(
                "{{\"tid\":1,\"start_ns\":100000000000,\"end_ns\":{},\"task_id\":1,\"label\":\"long\"}}\n",
                "{{\"tid\":1,\"start_ns\":5,\"end_ns\":25,\"task_id\":2,\"label\":\"early\"}}\n",
                "{{\"tid\":1,\"start_ns\":{},\"end_ns\":{},\"task_id\":3,\"label\":\"huge\"}}\n"
            ),
            100_000_000_000_u128 + u128::from(long_dur),
            huge_start,
            huge_start + 500,
        );
        let index = TaskStitchIndex::from_jsonl(&jsonl).unwrap();
        assert_eq!(index.intervals_loaded(), 3);
        assert_eq!(index.find(1, 10).unwrap().label, "early");
        let long = index.find(1, 102_500_000_000).unwrap();
        assert_eq!(long.label, "long");
        assert_eq!(long.end_ns - long.start_ns, u128::from(long_dur));
        let huge = index.find(1, huge_start + 250).unwrap();
        assert_eq!(huge.label, "huge");
        assert_eq!(huge.start_ns, huge_start);
        assert_eq!(huge.end_ns, huge_start + 500);
    }

    #[test]
    fn interrupted_file_keeps_complete_polls_but_rejects_malformed_lines() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let poll = r#"{"tid":1,"start_ns":0,"end_ns":20,"task_id":1,"label":"a"}"#;
        std::fs::write(file.path(), format!("{poll}\n{{\"tid\":")).unwrap();
        assert_eq!(
            TaskStitchIndex::from_path(file.path())
                .unwrap()
                .intervals_loaded(),
            1
        );
        std::fs::write(file.path(), format!("{poll}\n{{\"tid\":\n")).unwrap();
        assert!(TaskStitchIndex::from_path(file.path()).is_err());
    }

    #[test]
    fn tolerates_truncated_tail_with_warning_including_single_line_and_mid_utf8() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let poll = r#"{"tid":1,"start_ns":0,"end_ns":20,"task_id":1,"label":"a"}"#;
        std::fs::write(file.path(), format!("{poll}\n{{\"tid\":")).unwrap();
        let index = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(index.intervals_loaded(), 1);
        assert!(index.truncated_tail_dropped());
        assert_eq!(index.warnings().len(), 1);
        assert!(
            index.warnings()[0].contains("line 2"),
            "{:?}",
            index.warnings()
        );

        let summary =
            analyze_stitch_log_path(file.path(), &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert!(summary.truncated_tail_dropped);
        assert_eq!(summary.overall.count, 1);
        assert_eq!(summary.warnings.len(), 1);

        std::fs::write(file.path(), r#"{"tid":1,"start_ns":0"#).unwrap();
        let single = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(single.intervals_loaded(), 0);
        assert!(single.truncated_tail_dropped());
        assert!(
            single.warnings()[0].contains("line 1"),
            "{:?}",
            single.warnings()
        );

        let mut mid_utf8 = format!(
            "{poll}\n{{\"tid\":1,\"start_ns\":25,\"end_ns\":30,\"task_id\":2,\"label\":\"caf"
        )
        .into_bytes();
        mid_utf8.push(0xC3);
        std::fs::write(file.path(), &mid_utf8).unwrap();
        let utf8_idx = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(utf8_idx.intervals_loaded(), 1);
        assert!(utf8_idx.truncated_tail_dropped());
        assert!(utf8_idx.warnings()[0].contains("line 2"));
        let utf8_sum =
            analyze_stitch_log_path(file.path(), &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert_eq!(utf8_sum.overall.count, 1);
        assert!(utf8_sum.truncated_tail_dropped);

        let mut bad_utf8 = format!("{poll}\n{{\"tid\":1,\"label\":\"").into_bytes();
        bad_utf8.extend_from_slice(&[0xFF, b'"', b'}']);
        std::fs::write(file.path(), &bad_utf8).unwrap();
        assert!(TaskStitchIndex::from_path(file.path()).is_err());

        std::fs::write(file.path(), r#"{"tid":"oops"}"#).unwrap();
        assert!(TaskStitchIndex::from_path(file.path()).is_err());
    }

    #[test]
    fn parses_non_canonical_reordered_escaped_and_whitespace_json_lines() {
        let jsonl = r#"  { "label" : "db\t\"quoted\"\u0008" , "task_id" : 9 , "end_ns" : 450 , "start_ns" : 100 , "tid" : 7 , "extra" : [1, 2] }
{"kind":"clock_anchor","mono_ns":10,"unix_ns":20}
{"tid":7,"start_ns":500,"end_ns":600,"task_id":9,"label":"db\t\"quoted\"\u0008"}
"#;
        let index = TaskStitchIndex::from_jsonl(jsonl).unwrap();
        assert_eq!(index.intervals_loaded(), 2);
        assert_eq!(
            index.labels.len(),
            1,
            "repeated escaped labels should intern"
        );
        assert_eq!(index.find(7, 200).unwrap().label, "db\t\"quoted\"\u{8}");
        assert_eq!(index.find(7, 550).unwrap().label, "db\t\"quoted\"\u{8}");
        assert_eq!(
            index.summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS),
            analyze_stitch_jsonl(jsonl, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap()
        );
    }

    #[test]
    fn summarizes_percentiles_long_polls_workers_and_lifecycle_events() {
        use std::fmt::Write as _;
        let mut jsonl = String::new();
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"spawn","tid":10,"ts_ns":1,"task_id":1,"label":"src/lib.rs:10:5"}}"#
        );
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"spawn","tid":20,"ts_ns":2,"task_id":2,"label":"slow_job"}}"#
        );
        for i in 1..=90_u128 {
            let dur = i * 10_000;
            let label = if i == 1 {
                "src/lib.rs:10:5"
            } else {
                "fast_job"
            };
            let _ = writeln!(
                jsonl,
                r#"{{"tid":10,"start_ns":{},"end_ns":{},"task_id":1,"label":"{label}"}}"#,
                i * 100_000,
                i * 100_000 + dur
            );
        }
        for i in 1..=10_u128 {
            let dur = i * 1_000_000;
            let _ = writeln!(
                jsonl,
                r#"{{"tid":20,"start_ns":{},"end_ns":{},"task_id":2,"label":"slow_job"}}"#,
                i * 20_000_000,
                i * 20_000_000 + dur
            );
        }
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"terminate","tid":10,"ts_ns":999,"task_id":1}}"#
        );
        let _ = writeln!(
            jsonl,
            r#"{{"tid":10,"start_ns":500,"end_ns":400,"task_id":1,"label":"fast_job"}}"#
        );

        let summary = analyze_stitch_jsonl(&jsonl, &[1_000_000, 5_000_000, 10_000_000]).unwrap();
        let indexed_summary = TaskStitchIndex::from_jsonl(&jsonl)
            .unwrap()
            .summarize(&[1_000_000, 5_000_000, 10_000_000]);
        assert_eq!(summary, indexed_summary);
        assert_eq!(summary.spawn_events, 2);
        assert_eq!(summary.terminate_events, 1);
        assert_eq!(summary.skipped_reversed_intervals, 1);
        assert!(!summary.truncated_tail_dropped);
        assert_eq!(summary.overall.count, 100);
        assert_eq!(summary.overall.p50_ns, 500_000);
        assert_eq!(summary.overall.p95_ns, 5_000_000);
        assert_eq!(summary.overall.p99_ns, 9_000_000);
        assert_eq!(summary.overall.p99_9_ns, 10_000_000);
        assert_eq!(summary.overall.max_ns, 10_000_000);
        assert_eq!(summary.overall.long_polls[&1_000_000], 10);
        assert_eq!(summary.overall.long_polls[&5_000_000], 6);
        assert_eq!(summary.overall.long_polls[&10_000_000], 1);

        assert_eq!(summary.by_task.len(), 2);
        assert_eq!(summary.by_task[0].task_id, 2);
        assert_eq!(summary.by_task[0].label, "slow_job");
        assert_eq!(summary.by_task[0].stats.total_busy_ns, 55_000_000);
        assert_eq!(summary.by_task[1].task_id, 1);
        assert_eq!(summary.by_task[1].label, "fast_job");
        assert_eq!(summary.by_task[1].stats.total_busy_ns, 40_950_000);

        assert_eq!(summary.workers.len(), 2);
        assert_eq!(summary.workers[0].tid, 20);
        assert_eq!(summary.workers[0].poll_count, 10);
        assert!((summary.workers[0].share_pct - 57.321_521_6).abs() < 1e-6);
        assert_eq!(summary.workers[1].tid, 10);
        assert_eq!(summary.workers[1].poll_count, 90);

        let text = summary.text();
        assert!(text.contains("polls=100"), "{text}");
        assert!(text.contains("lifecycle: spawns=2 terminates=1"), "{text}");
        assert!(text.contains("fast_job"), "{text}");
        assert!(text.contains("slow_job"), "{text}");
    }

    #[test]
    fn resumes_outer_poll_after_nested_polls_end() {
        let index = TaskStitchIndex::from_jsonl(
            r#"{"tid":1,"start_ns":0,"end_ns":20,"task_id":1,"label":"outer"}
{"tid":1,"start_ns":2,"end_ns":3,"task_id":3,"label":"inner"}
{"tid":1,"start_ns":2,"end_ns":5,"task_id":2,"label":"middle"}"#,
        )
        .unwrap();
        assert_eq!(index.find(1, 2).unwrap().task_id, 3);
        assert_eq!(index.find(1, 4).unwrap().task_id, 2);
        assert_eq!(index.find(1, 10).unwrap().task_id, 1);
        assert!(index.find(1, 21).is_none());
    }

    #[test]
    fn injects_task_frame_at_tokio_poll_boundary() {
        let frames = vec![
            "thread_start".to_owned(),
            "tokio::runtime::task::raw::poll::<BlockingTask<Launch>>".to_owned(),
            "tokio::runtime::scheduler::multi_thread::worker::run".to_owned(),
            "tokio::runtime::task::raw::poll::<Instrumented<app_task>>".to_owned(),
            "app_task".to_owned(),
            "std::thread::functions::sleep".to_owned(),
            "__semwait_signal".to_owned(),
        ];
        let stitched = inject_task_frame(&frames, "blocking_poll_task");
        assert_eq!(stitched[4], "[task] blocking_poll_task");
        assert_eq!(stitched[5], "app_task");
    }

    #[test]
    fn stitch_preserves_exact_os_join_and_unattributed_weights() {
        let scheduler = r#"<trace>
<row><start-time>0</start-time><thread id="t" fmt="worker (0x2a)"><tid>42</tid></thread><thread-state id="b">Blocked</thread-state><duration>100</duration><process id="p"><pid>7</pid></process></row>
<row><start-time>10000000</start-time><thread ref="t"/><thread-state ref="b"/><duration>2000000</duration><process ref="p"/></row>
<row><start-time>20000000</start-time><thread ref="t"/><thread-state ref="b"/><duration>3000000</duration><process ref="p"/></row>
<row><start-time>30000000</start-time><thread ref="t"/><thread-state ref="b"/><duration>4000000</duration><process ref="p"/></row>
</trace>"#;
        let switches = r#"<trace>
<row><event-time>9999999</event-time><thread id="t"><tid>42</tid></thread><process id="p"><pid>7</pid></process><thread-state>Blocked</thread-state><tagged-backtrace id="s"><frame name="unrelated"/></tagged-backtrace></row>
<row><event-time>20000000</event-time><thread ref="t"/><process ref="p"/><thread-state>Runnable</thread-state><tagged-backtrace ref="s"/></row>
<row><event-time>30000000</event-time><thread ref="t"/><process ref="p"/><thread-state>Blocked</thread-state><sentinel/></row>
</trace>"#;
        let polls = TaskStitchIndex::from_jsonl(
            r#"{"tid":42,"start_ns":0,"end_ns":50000000,"task_id":3,"label":"read"}"#,
        )
        .unwrap();
        let (folded, stats) =
            stitch_xctrace_trace(0, scheduler, switches, &polls, Some(7)).unwrap();
        assert_eq!(stats.total_blocked_ns, 9_000_000);
        assert_eq!(stats.matched_samples, 0);
        assert_eq!(stats.stitched_ns, 0);
        assert_eq!(
            folded,
            "worker (tid:42);[conflict:state] 3000000\nworker (tid:42);[unmatched:missing_stack] 4000000\nworker (tid:42);[unmatched:no_sample] 2000000\n"
        );
    }

    #[test]
    fn stitches_xctrace_blocked_interval_with_demangled_frames() {
        let start_ns = parse_iso8601_unix_ns("2026-12-20T00:00:00.000Z").unwrap();
        let index = TaskStitchIndex::from_jsonl(&format!(
            r#"{{"tid":77,"start_ns":{},"end_ns":{},"task_id":9,"label":"blocking_poll_task"}}"#,
            start_ns + 1_000_000,
            start_ns + 500_000_000,
        ))
        .unwrap();
        let thread_state = r#"<trace-query-result><node><schema name="thread-state"/>
<row><start-time id="1">1000000</start-time><thread id="2" fmt="tokio-rt-worker (0x4d) (app, pid: 10)"><tid id="3">77</tid><process id="4"><pid id="5">10</pid></process></thread><thread-state id="6">Blocked</thread-state><duration id="7">250000000</duration><process ref="4"/></row>
</node></trace-query-result>"#;
        let switch_sample = r#"<trace-query-result><node><schema name="context-switch-sample"/>
<row><event-time id="1">1000000</event-time><thread id="2"><tid id="3">77</tid><process id="4"><pid id="5">10</pid></process></thread><process ref="4"/><thread-state>Blocked</thread-state><tagged-backtrace id="6"><frame name="__semwait_signal"/><frame name="_RNvNtCsfQfHhyvAE2O_3std2rt19lang_start_internal"/><frame name="tokio::runtime::task::raw::poll"/><frame name="thread_start"/></tagged-backtrace></row>
</node></trace-query-result>"#;

        let (folded, stats) =
            stitch_xctrace_trace(start_ns, thread_state, switch_sample, &index, Some(10)).unwrap();
        assert_eq!(stats.matched_samples, 1);
        assert_eq!(stats.stitched_ns, 250_000_000);
        assert!(
            folded.contains(
                "tokio-rt-worker (tid:77);thread_start;tokio::runtime::task::raw::poll;[task] blocking_poll_task;std::rt::lang_start_internal;__semwait_signal 250000000"
            ),
            "unexpected folded output: {folded}"
        );

        let brief = TaskStitchIndex::from_jsonl(
            r#"{"tid":77,"start_ns":125900000,"end_ns":126100000,"task_id":3,"label":"brief"}"#,
        )
        .unwrap();
        let (plain, stats) =
            stitch_xctrace_trace(0, thread_state, switch_sample, &brief, Some(10)).unwrap();
        assert_eq!(stats.stitched_ns, 0);
        assert_eq!(plain, folded.replace(";[task] blocking_poll_task", ""));
    }

    #[test]
    fn rayon_lifecycle_preserves_job_scope_and_stack_boundary() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v2_header(base, 1, 1);
        buf[5] = HSTL_FLAG_RAYON_JOBS;
        push_hstl_label(&mut buf, 0, "tile");
        push_hstl_tid(&mut buf, 0, 1);
        push_hstl_spawn(&mut buf, 0, 1, 7, base);
        push_hstl_poll_compact(&mut buf, 0, 0, 1_500, 7, 10);
        let summary = analyze_stitch_bytes(&buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert!(summary.has_rayon_jobs);
        assert!(!summary.has_runtime_hooks);
        assert_eq!(summary.spawn_events, 1);
        assert_eq!(
            summary,
            TaskStitchIndex::from_bytes(&buf)
                .unwrap()
                .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS)
        );
        let frames = ["rayon_core::job::StackJob::execute", "draw"].map(str::to_owned);
        assert_eq!(
            inject_task_frame(&frames, "tile"),
            ["rayon_core::job::StackJob::execute", "[task] tile", "draw"]
        );
    }

    #[test]
    fn hstl_v2_header_provenance_flags_and_legacy_spawn_fallback() {
        let base = 1_700_000_000_000_000_000_u128;

        let mut hooks_buf = hstl_v2_header(base, 1, 1);
        hooks_buf[5] = HSTL_FLAG_RUNTIME_HOOKS;
        push_hstl_label(&mut hooks_buf, 0, "worker");
        push_hstl_tid(&mut hooks_buf, 0, 1);
        push_hstl_poll_compact(&mut hooks_buf, 0, 0, 1_000, 1, 0);

        let hooks = analyze_stitch_bytes(&hooks_buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let hooks_indexed = TaskStitchIndex::from_bytes(&hooks_buf)
            .unwrap()
            .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(hooks, hooks_indexed);
        assert_eq!(hooks.spawn_events, 0);
        assert!(hooks.has_runtime_hooks);
        assert!(!hooks.has_instrumented_futures);
        assert!(!hooks.has_tracing_spans);

        let mut combo_buf = hstl_v2_header(base, 1, 1);
        combo_buf[5] = HSTL_FLAG_INSTRUMENTED_FUTURES | HSTL_FLAG_TRACING_SPANS;
        push_hstl_label(&mut combo_buf, 0, "future_work");
        push_hstl_tid(&mut combo_buf, 0, 1);
        push_hstl_poll_compact(&mut combo_buf, 0, 0, 2_000, 1, 0);

        let combo = analyze_stitch_bytes(&combo_buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let combo_indexed = TaskStitchIndex::from_bytes(&combo_buf)
            .unwrap()
            .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(combo, combo_indexed);
        assert!(combo.has_instrumented_futures);
        assert!(combo.has_tracing_spans);
        assert!(!combo.has_runtime_hooks);

        let mut legacy_spawn = hstl_v2_header(base, 1, 1);
        push_hstl_label(&mut legacy_spawn, 0, "spawned_task");
        push_hstl_tid(&mut legacy_spawn, 0, 1);
        push_hstl_spawn(&mut legacy_spawn, 0, 1, 7, base);
        push_hstl_poll_compact(&mut legacy_spawn, 0, 0, 1_500, 7, 10);

        let legacy = analyze_stitch_bytes(&legacy_spawn, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert_eq!(legacy.spawn_events, 1);
        assert!(legacy.has_runtime_hooks);
        assert!(!legacy.has_instrumented_futures);
        assert!(!legacy.has_tracing_spans);

        let mut unknown_flag = hstl_v2_header(base, 1, 1);
        unknown_flag[5] = 1 << 7;
        assert!(analyze_stitch_bytes(&unknown_flag, &DEFAULT_LONG_POLL_THRESHOLDS_NS).is_err());

        let mut nonzero_reserved = hstl_v2_header(base, 1, 1);
        nonzero_reserved[6] = 1;
        assert!(analyze_stitch_bytes(&nonzero_reserved, &DEFAULT_LONG_POLL_THRESHOLDS_NS).is_err());

        let mut v1_flag = hstl_v1_header(base);
        v1_flag[5] = HSTL_FLAG_RUNTIME_HOOKS;
        assert!(analyze_stitch_bytes(&v1_flag, &DEFAULT_LONG_POLL_THRESHOLDS_NS).is_err());
    }

    #[test]
    fn preserves_distinct_labels_sharing_task_id_zero_and_nonzero() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v2_header(base, 1, 1);
        push_hstl_label(&mut buf, 0, "src/main.rs:10:5");
        push_hstl_label(&mut buf, 1, "future_a");
        push_hstl_label(&mut buf, 2, "future_b");
        push_hstl_label(&mut buf, 3, "outer");
        push_hstl_label(&mut buf, 4, "[span] db_query");
        push_hstl_tid(&mut buf, 0, 1);
        push_hstl_poll_chunk_16(
            &mut buf,
            0,
            0,
            &[
                (0, 1_000, 0, 0),
                (2_000, 2_000, 0, 1),
                (5_000, 3_000, 0, 2),
                (9_000, 500, 7, 0),
                (10_000, 1_500, 7, 3),
                (12_000, 4_000, 7, 4),
            ],
        );

        let streamed = analyze_stitch_bytes(&buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let indexed = TaskStitchIndex::from_bytes(&buf)
            .unwrap()
            .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(streamed, indexed);
        assert!(streamed.has_tracing_spans);
        assert_eq!(streamed.by_task.len(), 5);

        let task_zero: Vec<(&str, u128)> = streamed
            .by_task
            .iter()
            .filter(|task| task.task_id == 0)
            .map(|task| (task.label.as_str(), task.stats.total_busy_ns))
            .collect();
        assert_eq!(
            task_zero,
            vec![
                ("future_b", 3_000),
                ("future_a", 2_000),
                ("src/main.rs:10:5", 1_000),
            ]
        );

        let task_seven: Vec<(&str, u128)> = streamed
            .by_task
            .iter()
            .filter(|task| task.task_id == 7)
            .map(|task| (task.label.as_str(), task.stats.total_busy_ns))
            .collect();
        assert_eq!(
            task_seven,
            vec![("[span] db_query", 4_000), ("outer", 2_000)]
        );
    }

    #[test]
    fn detects_span_labels_even_when_unreferenced_by_task_summary() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v2_header(base, 1, 1);
        push_hstl_label(&mut buf, 0, "worker_future");
        push_hstl_label(&mut buf, 1, "[span] myapp::handle");
        push_hstl_tid(&mut buf, 0, 1);
        push_hstl_poll_compact(&mut buf, 0, 0, 5_000, 1, 0);

        let streamed = analyze_stitch_bytes(&buf, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        assert!(streamed.has_tracing_spans);
        assert_eq!(streamed.by_task.len(), 1);
        assert_eq!(streamed.by_task[0].label, "worker_future");

        let jsonl = concat!(
            r#"{"tid":1,"start_ns":0,"end_ns":1000,"task_id":0,"label":"future_root"}"#,
            "\n",
            r#"{"tid":1,"start_ns":1000,"end_ns":2500,"task_id":0,"label":"[span] req"}"#,
            "\n",
        );
        let text_sum = analyze_stitch_jsonl(jsonl, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let text_idx = TaskStitchIndex::from_jsonl(jsonl)
            .unwrap()
            .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(text_sum, text_idx);
        assert!(text_sum.has_tracing_spans);
        assert_eq!(text_sum.by_task.len(), 2);

        let spawn_only_span =
            r#"{"kind":"spawn","tid":1,"ts_ns":0,"task_id":9,"label":"[span] spawned"}"#;
        let spawn_sum =
            analyze_stitch_jsonl(spawn_only_span, &DEFAULT_LONG_POLL_THRESHOLDS_NS).unwrap();
        let spawn_idx = TaskStitchIndex::from_jsonl(spawn_only_span)
            .unwrap()
            .summarize(&DEFAULT_LONG_POLL_THRESHOLDS_NS);
        assert_eq!(spawn_sum, spawn_idx);
        assert!(spawn_sum.has_tracing_spans);
        assert!(spawn_sum.has_runtime_hooks);

        let default_json = serde_json::to_value(StitchLogSummary::default()).unwrap();
        assert!(default_json.get("has_instrumented_futures").is_none());
        assert!(default_json.get("has_tracing_spans").is_none());
        assert!(default_json.get("has_runtime_hooks").is_none());
    }

    #[test]
    fn typed_jobs_separate_same_named_futures_and_exclude_same_thread_nesting() {
        let mut log = hstl_v2_header(100, 1, 1);
        log[5] = HSTL_FLAG_INSTRUMENTED_FUTURES | HSTL_FLAG_RAYON_JOBS;
        push_hstl_label(&mut log, 0, "same");
        let tag = log.len();
        push_hstl_label(&mut log, 1, "same");
        log[tag] = TAG_RAYON_LABEL_DEF;
        push_hstl_tid(&mut log, 0, 7);
        push_hstl_tid(&mut log, 1, 8);
        push_hstl_poll_compact(&mut log, 0, 0, 20, 1, 0);
        push_hstl_poll_chunk_16(&mut log, 1, 20, &[(0, 10, 1, 1)]);
        let activity = |bytes: &[u8]| {
            sweep_stitch_reader(Cursor::new(bytes), 16)
                .unwrap()
                .mixed
                .unwrap()
        };
        assert_eq!(activity(&log).concurrent_ns, 0);
        push_hstl_poll_compact(&mut log, 0, 1, 5, 2, 0);
        assert_eq!(activity(&log).shared_thread_ns, 5);
        assert_eq!(activity(&log).concurrent_ns, 0);
        push_hstl_poll_chunk_16(&mut log, 1, 10, &[(0, 5, 2, 1), (6, 4, 3, 1)]);
        let a = activity(&log);
        assert_eq!((a.tokio_active_ns, a.rayon_active_ns), (20, 24));
        assert_eq!((a.concurrent_ns, a.concurrent_windows), (9, 2));
        assert_eq!(a.peak_window_unix_ns, Some([110, 115]));
        assert_eq!(a.peak_concurrent_workers, 2);
        log[tag] = TAG_LABEL_DEF;
        assert!(
            sweep_stitch_reader(Cursor::new(&log), 16)
                .unwrap()
                .mixed
                .is_none()
        );
    }

    #[test]
    fn interval_sweep_handles_nesting_gaps_tail_touching_and_limit() {
        let base = 1_700_000_000_000_000_000_u128;
        let mut buf = hstl_v2_header(base, 2, 1);
        buf[5] = HSTL_FLAG_RAYON_JOBS;
        push_hstl_label(&mut buf, 0, "job");
        push_hstl_tid(&mut buf, 0, 1);
        push_hstl_tid(&mut buf, 1, 2);
        push_hstl_spawn(&mut buf, 0, 1, 1, base);
        // Scaled by 2/1 -> W1: [0, 100), nested [20, 60), [100, 100), gap [100, 140), [140, 200)
        //                   W2: [40, 100)
        push_hstl_poll_chunk_16(
            &mut buf,
            0,
            0,
            &[(0, 50, 1, 0), (10, 20, 2, 0), (50, 0, 3, 0), (70, 30, 4, 0)],
        );
        push_hstl_poll_chunk_16(&mut buf, 1, 0, &[(20, 30, 5, 0)]);

        let sweep = sweep_stitch_reader(Cursor::new(&buf), 16).unwrap();
        assert!(sweep.has_rayon_jobs);
        assert!(!sweep.has_runtime_hooks);
        assert_eq!(sweep.spawn_events, 1);
        assert_eq!(sweep.terminate_events, 0);
        assert_eq!(sweep.interval_count, 5);
        assert_eq!(sweep.zero_duration_intervals, 1);
        assert_eq!(sweep.distinct_workers, 2);
        assert_eq!(sweep.min_start_ns, base);
        assert_eq!(sweep.max_end_ns, base + 200);
        assert_eq!(sweep.interval_busy_ns, 260);
        assert_eq!(sweep.wall_union_ns, 160);
        assert_eq!(sweep.idle_ns, 40);
        assert_eq!(sweep.idle_windows, 1);
        assert_eq!(sweep.overlap_ns, 60);
        assert_eq!(sweep.same_worker_overlap_intervals, 1);
        assert_eq!(sweep.same_worker_overlap_ns, 40);
        assert_eq!(sweep.peak_concurrency, 2);
        assert_eq!(sweep.peak_interval_depth, 3);
        assert_eq!(sweep.weighted_concurrency_ns, 220);
        assert_eq!(sweep.serial_tail_ns, 60);
        assert!(!sweep.sweep_limit_hit);

        let limited = sweep_stitch_reader(Cursor::new(&buf), 2).unwrap();
        assert!(limited.sweep_limit_hit);
        assert_eq!(limited.interval_count, 5);
        assert_eq!(limited.interval_busy_ns, 260);
        assert_eq!(limited.wall_union_ns, 0);
    }
}
