use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use hashbrown::HashTable;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

pub const STITCH_LOG_ENV: &str = "HOTLAP_STITCH_LOG";
pub const STITCH_LOG_FILE: &str = "profile.raw.task-stitch.jsonl";
pub const STACKS_STITCHED_FOLDED: &str = "stacks.stitched.folded";
pub const DEFAULT_LONG_POLL_THRESHOLDS_NS: [u64; 3] = [
    1_000_000,  // 1 ms
    5_000_000,  // 5 ms
    10_000_000, // 10 ms
];

const NO_PARENT: u32 = u32::MAX;
const STREAM_BUF_CAPACITY: usize = 64 * 1024;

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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StitchLogSummary {
    pub overall: PollDurationStats,
    pub by_task: Vec<TaskPollSummary>,
    pub workers: Vec<WorkerBalanceSummary>,
    pub spawn_events: usize,
    pub terminate_events: usize,
    pub skipped_reversed_intervals: usize,
    pub truncated_tail_dropped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl StitchLogSummary {
    /// Renders a concise human-readable report of poll latency tails and worker balance.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "polls={} total_busy_ns={} p50_ns={} p95_ns={} p99_ns={} p99_9_ns={} max_ns={}",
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
            let _ = writeln!(out, "long_polls: {parts}");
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
                    "tid {:>6} polls={:>6} busy_ns={} share={:.1}%",
                    worker.tid, worker.poll_count, worker.total_busy_ns, worker.share_pct
                );
            }
        }
        if !self.by_task.is_empty() {
            out.push_str("\nTop tasks by busy duration\n");
            for task in self.by_task.iter().take(25) {
                let _ = writeln!(
                    out,
                    "task {:>6} polls={:>6} busy_ns={} p50_ns={} p95_ns={} p99_ns={} max_ns={}  {}",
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

/// Compact 40-byte representation of a poll interval indexed by OS thread.
///
/// Storing `start_ns` as two `u64` halves removes 8 bytes of 16-byte `u128` padding
/// while preserving full 128-bit timestamp fidelity; `label_id` indexes into
/// [`TaskStitchIndex::labels`], and `parent` links nested polls (`NO_PARENT` = none).
#[derive(Clone, Copy, Debug)]
struct CompactPoll {
    start_ns_lo: u64,
    start_ns_hi: u64,
    duration_ns: u64,
    task_id: u64,
    label_id: u32,
    parent: u32,
}

impl CompactPoll {
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn new(start_ns: u128, end_ns: u128, task_id: u64, label_id: u32) -> Self {
        Self {
            start_ns_lo: start_ns as u64,
            start_ns_hi: (start_ns >> 64) as u64,
            duration_ns: u64::try_from(end_ns - start_ns).unwrap_or(u64::MAX),
            task_id,
            label_id,
            parent: NO_PARENT,
        }
    }

    #[inline]
    fn start_ns(self) -> u128 {
        u128::from(self.start_ns_lo) | (u128::from(self.start_ns_hi) << 64)
    }

    #[inline]
    fn end_ns(self) -> u128 {
        self.start_ns().saturating_add(u128::from(self.duration_ns))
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
        use std::hash::BuildHasher as _;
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

type PollsByThread = FxHashMap<u64, Vec<CompactPoll>>;

#[derive(Clone, Debug, Default)]
pub struct TaskStitchIndex {
    by_tid: PollsByThread,
    labels: Vec<Box<str>>,
    intervals_loaded: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
    truncated_tail_dropped: bool,
    warnings: Vec<String>,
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
    Spawn,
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
    // Fast 64-bit path covers all Unix nanosecond timestamps through year 2554.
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
            // `bytes` is a subslice of a valid UTF-8 `&str` split only at ASCII bytes.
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
                // Surrogate code points fall back to `serde_json` for pair decoding.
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

/// Strictly validates and parses canonical poll lines emitted by `hotlap-tokio`
/// in a single zero-allocation scan (reusing `unescape_buf` when a label contains escapes).
/// Any non-canonical shape (lifecycle events, whitespace, reordered fields, surrogate escapes,
/// malformed or truncated input) returns `None` and falls through to the full `serde_json`
/// single-pass visitor.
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
        // `line` is valid UTF-8 and we only stripped ASCII prefixes/suffixes, so the slice is valid UTF-8.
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
            Ok(ParsedLine::Spawn)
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
    warnings: Vec<String>,
}

impl StreamMeta {
    fn record_truncated_tail(&mut self, line_no: usize) {
        self.truncated_tail_dropped = true;
        self.warnings.push(format!(
            "ignored truncated trailing task stitch JSONL line (line {line_no})"
        ));
    }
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
                // An un-terminated final line cut off mid-UTF-8 codepoint (`error_len().is_none()`)
                // is an EOF-truncated tail from an unflushed process exit.
                if !has_newline && err.error_len().is_none() {
                    meta.record_truncated_tail(line_no);
                    break;
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, err));
            }
        };

        let trimmed = text.trim();
        match parse_stitch_line(trimmed, line_no, &mut unescape_buf) {
            Ok(record) => on_record(record),
            Err(err) if !has_newline && err.is_eof => {
                meta.record_truncated_tail(line_no);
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
                meta.record_truncated_tail(line_no);
                break;
            }
            Err(err) => return Err(err.message),
        }
    }

    Ok(meta)
}

#[inline]
fn percentile_index(len: usize, permille: usize) -> usize {
    let rank = len.saturating_mul(permille).div_ceil(1000);
    rank.saturating_sub(1).min(len - 1)
}

#[inline]
fn select_next_percentile(
    rest: &mut [u64],
    prev_idx: usize,
    target_idx: usize,
    prev_val: u64,
) -> (u64, usize, &mut [u64]) {
    if target_idx == prev_idx {
        return (prev_val, prev_idx, rest);
    }
    let rel = target_idx - prev_idx - 1;
    let (_, &mut val, next_rest) = rest.select_nth_unstable(rel);
    (val, target_idx, next_rest)
}

/// Computes exact nearest-rank percentiles (`p50`, `p95`, `p99`, `p99.9`, `max`) in O(n)
/// using `select_nth_unstable` instead of a full O(n log n) sort.
fn select_percentiles_in_place(durations: &mut [u64]) -> (u64, u64, u64, u64, u64) {
    let len = durations.len();
    if len == 0 {
        return (0, 0, 0, 0, 0);
    }
    let idx_50 = percentile_index(len, 500);
    let idx_95 = percentile_index(len, 950);
    let idx_99 = percentile_index(len, 990);
    let idx_999 = percentile_index(len, 999);

    let (_, &mut p50, rest) = durations.select_nth_unstable(idx_50);
    let (p95, prev_idx, rest) = select_next_percentile(rest, idx_50, idx_95, p50);
    let (p99, prev_idx, rest) = select_next_percentile(rest, prev_idx, idx_99, p95);
    let (p99_9, _, rest) = select_next_percentile(rest, prev_idx, idx_999, p99);
    let max = rest.iter().copied().max().unwrap_or(p99_9);
    (p50, p95, p99, p99_9, max)
}

fn compute_duration_stats_in_place(
    durations: &mut [u64],
    total_busy_ns: u128,
    thresholds_ns: &[u64],
) -> PollDurationStats {
    let mut long_counts: SmallVec<[usize; 4]> = smallvec::smallvec![0; thresholds_ns.len()];
    if !thresholds_ns.is_empty() {
        for &d in durations.iter() {
            for (count, &threshold) in long_counts.iter_mut().zip(thresholds_ns) {
                *count += usize::from(d >= threshold);
            }
        }
    }
    let mut long_polls = BTreeMap::new();
    for (&threshold, count) in thresholds_ns.iter().zip(long_counts) {
        long_polls.insert(threshold, count);
    }
    let (p50_ns, p95_ns, p99_ns, p99_9_ns, max_ns) = select_percentiles_in_place(durations);
    PollDurationStats {
        count: durations.len(),
        total_busy_ns,
        p50_ns,
        p95_ns,
        p99_ns,
        p99_9_ns,
        max_ns,
        long_polls,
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

struct TaskAccum {
    label: String,
    is_default_label: bool,
    durations: Vec<u64>,
    total_busy_ns: u128,
}

#[derive(Default)]
struct SummaryAccumulator {
    by_task: FxHashMap<u64, TaskAccum>,
    by_worker: FxHashMap<u64, (usize, u128)>,
    total_polls: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
}

#[derive(Clone, Copy)]
struct SummaryCounts {
    total_polls: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
}

fn finalize_stitch_summary<T>(
    tasks: FxHashMap<u64, T>,
    by_worker: FxHashMap<u64, (usize, u128)>,
    counts: SummaryCounts,
    long_poll_thresholds_ns: &[u64],
    meta: StreamMeta,
    mut unpack_task: impl FnMut(T) -> (String, Vec<u64>, u128),
) -> StitchLogSummary {
    let mut by_task = Vec::with_capacity(tasks.len());
    let mut overall_busy = 0_u128;
    let mut overall_max = 0_u64;
    let mut overall_long_polls: BTreeMap<u64, usize> = long_poll_thresholds_ns
        .iter()
        .map(|&threshold| (threshold, 0))
        .collect();

    let single_task = tasks.len() == 1;
    let mut all_durations = if single_task {
        Vec::new()
    } else {
        Vec::with_capacity(counts.total_polls)
    };
    let mut single_task_stats = None;

    for (task_id, raw_task) in tasks {
        let (label, mut durations, total_busy_ns) = unpack_task(raw_task);
        let stats =
            compute_duration_stats_in_place(&mut durations, total_busy_ns, long_poll_thresholds_ns);
        overall_busy = overall_busy.saturating_add(stats.total_busy_ns);
        overall_max = overall_max.max(stats.max_ns);
        for (&threshold, &count) in &stats.long_polls {
            *overall_long_polls.entry(threshold).or_default() += count;
        }
        if single_task {
            single_task_stats = Some(stats.clone());
        } else {
            all_durations.extend_from_slice(&durations);
        }
        drop(durations);
        by_task.push(TaskPollSummary {
            task_id,
            label,
            stats,
        });
    }

    let overall = if let Some(stats) = single_task_stats {
        stats
    } else {
        let (p50_ns, p95_ns, p99_ns, p99_9_ns, _) = select_percentiles_in_place(&mut all_durations);
        PollDurationStats {
            count: all_durations.len(),
            total_busy_ns: overall_busy,
            p50_ns,
            p95_ns,
            p99_ns,
            p99_9_ns,
            max_ns: overall_max,
            long_polls: overall_long_polls,
        }
    };

    by_task.sort_by(|left, right| {
        right
            .stats
            .total_busy_ns
            .cmp(&left.stats.total_busy_ns)
            .then_with(|| right.stats.count.cmp(&left.stats.count))
            .then_with(|| left.task_id.cmp(&right.task_id))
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
        warnings: meta.warnings,
    }
}

impl SummaryAccumulator {
    #[inline]
    fn ingest(&mut self, record: ParsedLine<'_>) {
        match record {
            ParsedLine::Spawn => self.spawn_events += 1,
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
                let dur_ns = u64::try_from(end_ns - start_ns).unwrap_or(u64::MAX);
                self.total_polls += 1;
                let worker_entry = self.by_worker.entry(tid).or_default();
                worker_entry.0 += 1;
                worker_entry.1 = worker_entry.1.saturating_add(u128::from(dur_ns));

                match self.by_task.entry(task_id) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        let is_default = is_default_location_label(&label);
                        slot.insert(TaskAccum {
                            label: label.into_owned(),
                            is_default_label: is_default,
                            durations: vec![dur_ns],
                            total_busy_ns: u128::from(dur_ns),
                        });
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        let task_entry = slot.get_mut();
                        if task_entry.is_default_label
                            && task_entry.label != *label
                            && !is_default_location_label(&label)
                        {
                            task_entry.label.clear();
                            task_entry.label.push_str(&label);
                            task_entry.is_default_label = false;
                        }
                        task_entry.total_busy_ns =
                            task_entry.total_busy_ns.saturating_add(u128::from(dur_ns));
                        task_entry.durations.push(dur_ns);
                    }
                }
            }
        }
    }

    fn finish(self, long_poll_thresholds_ns: &[u64], meta: StreamMeta) -> StitchLogSummary {
        finalize_stitch_summary(
            self.by_task,
            self.by_worker,
            SummaryCounts {
                total_polls: self.total_polls,
                spawn_events: self.spawn_events,
                terminate_events: self.terminate_events,
                skipped_reversed_intervals: self.skipped_reversed_intervals,
            },
            long_poll_thresholds_ns,
            meta,
            |acc| (acc.label, acc.durations, acc.total_busy_ns),
        )
    }
}

struct IndexBuilder {
    by_tid: PollsByThread,
    interner: LabelInterner,
    intervals_loaded: usize,
    spawn_events: usize,
    terminate_events: usize,
    skipped_reversed_intervals: usize,
}

impl IndexBuilder {
    fn new() -> Self {
        Self {
            by_tid: PollsByThread::default(),
            interner: LabelInterner::new(),
            intervals_loaded: 0,
            spawn_events: 0,
            terminate_events: 0,
            skipped_reversed_intervals: 0,
        }
    }

    #[inline]
    fn ingest(&mut self, record: ParsedLine<'_>) {
        match record {
            ParsedLine::Spawn => self.spawn_events += 1,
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
                let label_id = self.interner.intern(&label);
                self.by_tid
                    .entry(tid)
                    .or_default()
                    .push(CompactPoll::new(start_ns, end_ns, task_id, label_id));
                self.intervals_loaded += 1;
            }
        }
    }

    fn finish(mut self, meta: StreamMeta) -> TaskStitchIndex {
        for list in self.by_tid.values_mut() {
            list.shrink_to_fit();
            list.sort_unstable_by_key(|iv| (iv.start_ns(), std::cmp::Reverse(iv.end_ns())));
            // Link to the nearest earlier poll ending later. This skips expired
            // siblings and keeps gap lookups bounded by the nesting depth.
            for i in 1..list.len() {
                let current_end = list[i].end_ns();
                let mut parent = u32::try_from(i - 1).unwrap_or(NO_PARENT);
                while parent != NO_PARENT {
                    let candidate = list[parent as usize];
                    if candidate.end_ns() > current_end {
                        break;
                    }
                    parent = candidate.parent;
                }
                list[i].parent = parent;
            }
        }
        TaskStitchIndex {
            by_tid: self.by_tid,
            labels: self.interner.into_labels(),
            intervals_loaded: self.intervals_loaded,
            spawn_events: self.spawn_events,
            terminate_events: self.terminate_events,
            skipped_reversed_intervals: self.skipped_reversed_intervals,
            truncated_tail_dropped: meta.truncated_tail_dropped,
            warnings: meta.warnings,
        }
    }
}

impl TaskStitchIndex {
    /// Loads poll intervals (and counts optional lifecycle records) from a JSONL file emitted by
    /// `hotlap-tokio`. Tolerates a single EOF-truncated trailing line (recording a warning).
    ///
    /// # Errors
    ///
    /// Returns an `io::Error` if the file cannot be read or contains malformed JSON lines.
    pub fn from_path(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let reader = BufReader::with_capacity(STREAM_BUF_CAPACITY, file);
        let mut builder = IndexBuilder::new();
        let meta = stream_jsonl_reader(reader, |record| builder.ingest(record))?;
        Ok(builder.finish(meta))
    }

    /// Parses JSONL poll interval records (and optional lifecycle records) into a sorted per-TID
    /// lookup index. Tolerates a single EOF-truncated trailing line without a newline terminator.
    ///
    /// # Errors
    ///
    /// Returns an error if any complete non-empty line fails JSON deserialization or has an
    /// unsupported `kind`.
    pub fn from_jsonl(jsonl: &str) -> Result<Self, String> {
        let mut builder = IndexBuilder::new();
        let meta = stream_jsonl_str(jsonl, |record| builder.ingest(record))?;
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
    /// balance from the loaded intervals.
    #[must_use]
    pub fn summarize(&self, long_poll_thresholds_ns: &[u64]) -> StitchLogSummary {
        struct IndexedTaskAccum {
            label_id: u32,
            is_default_label: bool,
            durations: Vec<u64>,
            total_busy_ns: u128,
        }

        let mut by_task_raw: FxHashMap<u64, IndexedTaskAccum> = FxHashMap::default();
        let mut by_worker_raw: FxHashMap<u64, (usize, u128)> = FxHashMap::default();

        for (&tid, list) in &self.by_tid {
            let worker_entry = by_worker_raw.entry(tid).or_default();
            worker_entry.0 += list.len();
            let mut worker_busy = worker_entry.1;
            for &iv in list {
                let dur_ns = iv.duration_ns;
                worker_busy = worker_busy.saturating_add(u128::from(dur_ns));

                let task_entry = by_task_raw.entry(iv.task_id).or_insert_with(|| {
                    let is_default = is_default_location_label(&self.labels[iv.label_id as usize]);
                    IndexedTaskAccum {
                        label_id: iv.label_id,
                        is_default_label: is_default,
                        durations: Vec::new(),
                        total_busy_ns: 0,
                    }
                });
                if task_entry.is_default_label
                    && iv.label_id != task_entry.label_id
                    && !is_default_location_label(&self.labels[iv.label_id as usize])
                {
                    task_entry.label_id = iv.label_id;
                    task_entry.is_default_label = false;
                }
                task_entry.total_busy_ns =
                    task_entry.total_busy_ns.saturating_add(u128::from(dur_ns));
                task_entry.durations.push(dur_ns);
            }
            worker_entry.1 = worker_busy;
        }

        finalize_stitch_summary(
            by_task_raw,
            by_worker_raw,
            SummaryCounts {
                total_polls: self.intervals_loaded,
                spawn_events: self.spawn_events,
                terminate_events: self.terminate_events,
                skipped_reversed_intervals: self.skipped_reversed_intervals,
            },
            long_poll_thresholds_ns,
            StreamMeta {
                truncated_tail_dropped: self.truncated_tail_dropped,
                warnings: self.warnings.clone(),
            },
            |acc| {
                (
                    self.labels[acc.label_id as usize].to_string(),
                    acc.durations,
                    acc.total_busy_ns,
                )
            },
        )
    }

    /// Finds the active poll interval on `tid` containing `abs_unix_ns`.
    #[must_use]
    pub fn find(&self, tid: u64, abs_unix_ns: u128) -> Option<TaskPollIntervalRef<'_>> {
        let list = self.by_tid.get(&tid)?;
        let pos = list.partition_point(|iv| iv.start_ns() <= abs_unix_ns);
        let mut i = pos.checked_sub(1)?;
        loop {
            let candidate = list[i];
            let end_ns = candidate.end_ns();
            if abs_unix_ns <= end_ns {
                return Some(TaskPollIntervalRef {
                    tid,
                    start_ns: candidate.start_ns(),
                    end_ns,
                    task_id: candidate.task_id,
                    label: &self.labels[candidate.label_id as usize],
                });
            }
            if candidate.parent == NO_PARENT {
                return None;
            }
            i = candidate.parent as usize;
        }
    }

    fn poll_for_wait(
        &self,
        tid: u64,
        start: u128,
        duration: u64,
    ) -> Option<TaskPollIntervalRef<'_>> {
        // The trace's wall-clock origin is printed to milliseconds. Allow
        // that shift at either edge, but require the same poll to cover the
        // midpoint throughout the uncertainty window and be long enough.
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
        frame.contains("tokio::runtime::task::raw::poll")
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

/// Analyzes a `HOTLAP_STITCH_LOG` JSONL file for poll latency tails, long-poll counts,
/// lifecycle counts, and per-worker balance in a single streaming pass without materializing
/// a full [`TaskStitchIndex`].
///
/// # Errors
///
/// Returns an `io::Error` if the file cannot be read or contains malformed non-tail JSON lines.
pub fn analyze_stitch_log_path(
    path: &Path,
    long_poll_thresholds_ns: &[u64],
) -> io::Result<StitchLogSummary> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(STREAM_BUF_CAPACITY, file);
    let mut acc = SummaryAccumulator::default();
    let meta = stream_jsonl_reader(reader, |record| acc.ingest(record))?;
    Ok(acc.finish(long_poll_thresholds_ns, meta))
}

/// Analyzes `HOTLAP_STITCH_LOG` JSONL text for poll latency tails, long-poll counts,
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
    let mut acc = SummaryAccumulator::default();
    let meta = stream_jsonl_str(jsonl, |record| acc.ingest(record))?;
    Ok(acc.finish(long_poll_thresholds_ns, meta))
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

        // Single truncated line with no newline at all is also tolerated.
        std::fs::write(file.path(), r#"{"tid":1,"start_ns":0"#).unwrap();
        let single = TaskStitchIndex::from_path(file.path()).unwrap();
        assert_eq!(single.intervals_loaded(), 0);
        assert!(single.truncated_tail_dropped());
        assert!(
            single.warnings()[0].contains("line 1"),
            "{:?}",
            single.warnings()
        );

        // Mid-UTF-8 EOF-truncated trailing line (first byte of a 2-byte sequence at EOF).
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

        // Invalid UTF-8 byte in the middle of a line is still rejected.
        let mut bad_utf8 = format!("{poll}\n{{\"tid\":1,\"label\":\"").into_bytes();
        bad_utf8.extend_from_slice(&[0xFF, b'"', b'}']);
        std::fs::write(file.path(), &bad_utf8).unwrap();
        assert!(TaskStitchIndex::from_path(file.path()).is_err());

        // Type mismatch without EOF is still rejected.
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
        // 100 polls across 2 workers: task 1 has 90 polls (1..=90 ms * 0.01 = 10..=900 us),
        // task 2 has 10 polls (1000..=10000 us = 1..=10 ms).
        // Total = 100 polls: sorted durations are 10us, 20us, ..., 900us, 1ms, 2ms, ..., 10ms.
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"spawn","tid":10,"ts_ns":1,"task_id":1,"label":"src/lib.rs:10:5"}}"#
        );
        let _ = writeln!(
            jsonl,
            r#"{{"kind":"spawn","tid":20,"ts_ns":2,"task_id":2,"label":"slow_job"}}"#
        );
        for i in 1..=90_u128 {
            let dur = i * 10_000; // 10 us .. 900 us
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
            let dur = i * 1_000_000; // 1 ms .. 10 ms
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
        // Reversed interval should be skipped and counted.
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

        // Task 2 has 55 ms total busy; Task 1 has 40.95 ms total busy.
        assert_eq!(summary.by_task.len(), 2);
        assert_eq!(summary.by_task[0].task_id, 2);
        assert_eq!(summary.by_task[0].label, "slow_job");
        assert_eq!(summary.by_task[0].stats.total_busy_ns, 55_000_000);
        assert_eq!(summary.by_task[1].task_id, 1);
        assert_eq!(summary.by_task[1].label, "fast_job");
        assert_eq!(summary.by_task[1].stats.total_busy_ns, 40_950_000);

        // Worker 20 (55 ms) vs Worker 10 (40.95 ms).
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

        // A short poll at the midpoint cannot own the entire 250 ms wait.
        let brief = TaskStitchIndex::from_jsonl(
            r#"{"tid":77,"start_ns":125900000,"end_ns":126100000,"task_id":3,"label":"brief"}"#,
        )
        .unwrap();
        let (plain, stats) =
            stitch_xctrace_trace(0, thread_state, switch_sample, &brief, Some(10)).unwrap();
        assert_eq!(stats.stitched_ns, 0);
        assert_eq!(plain, folded.replace(";[task] blocking_poll_task", ""));
    }
}
