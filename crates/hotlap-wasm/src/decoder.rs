//! Zero-dependency `HWSM` decoder.
//!
//! [`decode_hwsm`] parses a complete byte stream into labels, typed events and
//! an optional summary snapshot. A trailing record cut off by EOF is tolerated
//! and reported via [`DecodedStream::truncated_tail`]; a bad magic or an
//! unsupported version is a hard [`DecodeError`].

use alloc::string::String;
use alloc::vec::Vec;

use crate::format;
use crate::summary::{SUMMARY_RECORD_LEN, SummarySnapshot};

/// Parsed stream header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Header flags, see `FLAG_*` in [`crate::format`].
    pub flags: u8,
    /// Base wall-clock time in Unix nanoseconds.
    pub base_unix_ns: u128,
    /// Monotonic tick numerator.
    pub tick_numer: u32,
    /// Monotonic tick denominator.
    pub tick_denom: u32,
}

/// One decoded event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Allocation, optionally sampled.
    Alloc {
        /// Interned label id.
        label_id: u32,
        /// Requested bytes.
        bytes: u64,
        /// Requested alignment.
        align: u32,
        /// Timestamp in nanoseconds.
        timestamp_ns: u64,
        /// Sampling stride, or 0 for an exhaustive record.
        stride: u32,
    },
    /// Deallocation.
    Dealloc {
        /// Interned label id.
        label_id: u32,
        /// Released bytes.
        bytes: u64,
        /// Timestamp in nanoseconds.
        timestamp_ns: u64,
    },
    /// Reallocation.
    Realloc {
        /// Interned label id.
        label_id: u32,
        /// Previous bytes.
        old_bytes: u64,
        /// Requested bytes.
        new_bytes: u64,
        /// Requested alignment.
        align: u32,
        /// Timestamp in nanoseconds.
        timestamp_ns: u64,
    },
    /// Span entry.
    SpanEnter {
        /// Interned label id.
        label_id: u32,
        /// Nesting depth.
        depth: u32,
        /// Start timestamp in nanoseconds.
        start_ns: u64,
    },
    /// Span exit with duration.
    SpanExit {
        /// Interned label id.
        label_id: u32,
        /// Nesting depth.
        depth: u32,
        /// Start timestamp in nanoseconds.
        start_ns: u64,
        /// Duration in nanoseconds.
        duration_ns: u64,
    },
    /// Standalone span duration.
    SpanDuration {
        /// Interned label id.
        label_id: u32,
        /// Start timestamp in nanoseconds.
        start_ns: u64,
        /// Duration in nanoseconds.
        duration_ns: u64,
        /// Nesting depth.
        depth: u32,
    },
    /// Async task poll interval.
    AsyncPoll {
        /// Task id.
        task_id: u64,
        /// Interned label id.
        label_id: u32,
        /// Start timestamp in nanoseconds.
        start_ns: u64,
        /// Duration in nanoseconds.
        duration_ns: u64,
    },
}

/// A fully decoded stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedStream {
    /// Parsed header.
    pub header: Header,
    /// Interned labels in definition order.
    pub labels: Vec<(u32, String)>,
    /// Events in stream order.
    pub events: Vec<Event>,
    /// Last summary snapshot, when one was present.
    pub summary: Option<SummarySnapshot>,
    /// True when the final record was cut off by EOF.
    pub truncated_tail: bool,
}

/// Aggregated counters for a stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamSummary {
    /// Number of interned labels.
    pub label_count: u64,
    /// Allocation events.
    pub alloc_events: u64,
    /// Deallocation events.
    pub dealloc_events: u64,
    /// Reallocation events.
    pub realloc_events: u64,
    /// Span enter/exit/duration events.
    pub span_events: u64,
    /// Async poll events.
    pub async_poll_events: u64,
    /// Sum of requested allocation bytes.
    pub allocated_bytes: u64,
    /// Sum of released bytes.
    pub deallocated_bytes: u64,
    /// Sum of reallocated new sizes.
    pub reallocated_bytes: u64,
    /// Last summary snapshot, when present.
    pub summary: Option<SummarySnapshot>,
    /// True when the final record was cut off by EOF.
    pub truncated_tail: bool,
}

/// Errors that make a stream undecodable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The stream ended before a complete header.
    TruncatedHeader {
        /// Available bytes.
        len: usize,
    },
    /// The magic did not match `HWSM`.
    BadMagic {
        /// First four bytes that were found.
        found: [u8; 4],
    },
    /// The version byte is not supported.
    UnsupportedVersion {
        /// Version that was found.
        version: u8,
    },
    /// A record tag is unknown, which means the stream is corrupt rather than
    /// merely truncated.
    UnknownTag {
        /// Unknown tag byte.
        tag: u8,
        /// Byte offset of the tag.
        offset: usize,
    },
    /// A label definition was not valid UTF-8.
    InvalidLabelUtf8 {
        /// Byte offset of the label payload.
        offset: usize,
    },
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TruncatedHeader { len } => {
                write!(f, "HWSM stream too short for a header: {len} bytes")
            }
            Self::BadMagic { found } => write!(f, "bad HWSM magic: {found:?}"),
            Self::UnsupportedVersion { version } => {
                write!(f, "unsupported HWSM version: {version}")
            }
            Self::UnknownTag { tag, offset } => {
                write!(f, "unknown HWSM record tag {tag} at offset {offset}")
            }
            Self::InvalidLabelUtf8 { offset } => {
                write!(f, "invalid UTF-8 in HWSM label at offset {offset}")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for DecodeError {}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut raw = [0_u8; 8];
    raw.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(raw)
}

fn parse_header(bytes: &[u8]) -> Result<Header, DecodeError> {
    if bytes.len() < format::HEADER_LEN {
        return Err(DecodeError::TruncatedHeader { len: bytes.len() });
    }
    if !bytes.starts_with(&format::MAGIC) {
        let mut found = [0_u8; 4];
        found.copy_from_slice(&bytes[0..4]);
        return Err(DecodeError::BadMagic { found });
    }
    if bytes[4] != format::VERSION {
        return Err(DecodeError::UnsupportedVersion { version: bytes[4] });
    }
    let mut base = [0_u8; 16];
    base.copy_from_slice(&bytes[8..24]);
    Ok(Header {
        flags: bytes[5],
        base_unix_ns: u128::from_le_bytes(base),
        tick_numer: read_u32(bytes, 24),
        tick_denom: read_u32(bytes, 28),
    })
}

fn remaining(bytes: &[u8], pos: usize, needed: usize) -> bool {
    bytes.len().saturating_sub(pos) >= needed
}

/// Decodes a complete `HWSM` stream.
///
/// # Errors
///
/// Returns a [`DecodeError`] for a short header, bad magic, unsupported version,
/// unknown record tag, or an invalid UTF-8 label. An incomplete trailing record
/// is not an error; it sets [`DecodedStream::truncated_tail`].
#[allow(clippy::too_many_lines)]
pub fn decode_hwsm(bytes: &[u8]) -> Result<DecodedStream, DecodeError> {
    let header = parse_header(bytes)?;
    let mut labels = Vec::new();
    let mut events = Vec::new();
    let mut summary = None;
    let mut truncated_tail = false;
    let mut pos = format::HEADER_LEN;

    while pos < bytes.len() {
        let tag = bytes[pos];
        let ok = match tag {
            format::TAG_LABEL_DEF => {
                if !remaining(bytes, pos, format::LABEL_HEADER_LEN) {
                    truncated_tail = true;
                    break;
                }
                let id = read_u32(bytes, pos + 1);
                let len = usize::from(read_u16(bytes, pos + 5));
                let start = pos + format::LABEL_HEADER_LEN;
                if !remaining(bytes, start, len) {
                    truncated_tail = true;
                    break;
                }
                let Ok(label) = core::str::from_utf8(&bytes[start..start + len]) else {
                    return Err(DecodeError::InvalidLabelUtf8 { offset: start });
                };
                labels.push((id, String::from(label)));
                pos = start + len;
                true
            }
            format::TAG_ALLOC => {
                if !remaining(bytes, pos, format::ALLOC_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::Alloc {
                    label_id: read_u32(bytes, pos + 1),
                    bytes: read_u64(bytes, pos + 5),
                    align: read_u32(bytes, pos + 13),
                    timestamp_ns: read_u64(bytes, pos + 17),
                    stride: 0,
                });
                pos += format::ALLOC_RECORD_LEN;
                true
            }
            format::TAG_ALLOC_SAMPLED => {
                if !remaining(bytes, pos, format::ALLOC_SAMPLED_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::Alloc {
                    label_id: read_u32(bytes, pos + 1),
                    bytes: read_u64(bytes, pos + 5),
                    align: read_u32(bytes, pos + 13),
                    timestamp_ns: read_u64(bytes, pos + 17),
                    stride: read_u32(bytes, pos + 25),
                });
                pos += format::ALLOC_SAMPLED_RECORD_LEN;
                true
            }
            format::TAG_DEALLOC => {
                if !remaining(bytes, pos, format::DEALLOC_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::Dealloc {
                    label_id: read_u32(bytes, pos + 1),
                    bytes: read_u64(bytes, pos + 5),
                    timestamp_ns: read_u64(bytes, pos + 13),
                });
                pos += format::DEALLOC_RECORD_LEN;
                true
            }
            format::TAG_REALLOC => {
                if !remaining(bytes, pos, format::REALLOC_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::Realloc {
                    label_id: read_u32(bytes, pos + 1),
                    old_bytes: read_u64(bytes, pos + 5),
                    new_bytes: read_u64(bytes, pos + 13),
                    align: read_u32(bytes, pos + 21),
                    timestamp_ns: read_u64(bytes, pos + 25),
                });
                pos += format::REALLOC_RECORD_LEN;
                true
            }
            format::TAG_SPAN_ENTER => {
                if !remaining(bytes, pos, format::SPAN_ENTER_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::SpanEnter {
                    label_id: read_u32(bytes, pos + 1),
                    depth: read_u32(bytes, pos + 5),
                    start_ns: read_u64(bytes, pos + 9),
                });
                pos += format::SPAN_ENTER_RECORD_LEN;
                true
            }
            format::TAG_SPAN_EXIT => {
                if !remaining(bytes, pos, format::SPAN_EXIT_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::SpanExit {
                    label_id: read_u32(bytes, pos + 1),
                    depth: read_u32(bytes, pos + 5),
                    start_ns: read_u64(bytes, pos + 9),
                    duration_ns: read_u64(bytes, pos + 17),
                });
                pos += format::SPAN_EXIT_RECORD_LEN;
                true
            }
            format::TAG_SPAN_DURATION => {
                if !remaining(bytes, pos, format::SPAN_DURATION_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::SpanDuration {
                    label_id: read_u32(bytes, pos + 1),
                    start_ns: read_u64(bytes, pos + 5),
                    duration_ns: read_u64(bytes, pos + 13),
                    depth: read_u32(bytes, pos + 21),
                });
                pos += format::SPAN_DURATION_RECORD_LEN;
                true
            }
            format::TAG_ASYNC_POLL => {
                if !remaining(bytes, pos, format::ASYNC_POLL_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                events.push(Event::AsyncPoll {
                    task_id: read_u64(bytes, pos + 1),
                    label_id: read_u32(bytes, pos + 9),
                    start_ns: read_u64(bytes, pos + 13),
                    duration_ns: read_u64(bytes, pos + 21),
                });
                pos += format::ASYNC_POLL_RECORD_LEN;
                true
            }
            format::TAG_SUMMARY => {
                if !remaining(bytes, pos, SUMMARY_RECORD_LEN) {
                    truncated_tail = true;
                    break;
                }
                summary = SummarySnapshot::decode_body(&bytes[pos + 1..pos + SUMMARY_RECORD_LEN]);
                pos += SUMMARY_RECORD_LEN;
                true
            }
            _ => return Err(DecodeError::UnknownTag { tag, offset: pos }),
        };
        if !ok {
            break;
        }
    }

    Ok(DecodedStream {
        header,
        labels,
        events,
        summary,
        truncated_tail,
    })
}

/// Decodes and aggregates a stream.
///
/// # Errors
///
/// Same as [`decode_hwsm`].
pub fn summarize_hwsm(bytes: &[u8]) -> Result<StreamSummary, DecodeError> {
    let decoded = decode_hwsm(bytes)?;
    let mut summary = StreamSummary {
        label_count: decoded.labels.len() as u64,
        summary: decoded.summary,
        truncated_tail: decoded.truncated_tail,
        ..StreamSummary::default()
    };
    for event in &decoded.events {
        match event {
            Event::Alloc { bytes, .. } => {
                summary.alloc_events = summary.alloc_events.saturating_add(1);
                summary.allocated_bytes = summary.allocated_bytes.saturating_add(*bytes);
            }
            Event::Dealloc { bytes, .. } => {
                summary.dealloc_events = summary.dealloc_events.saturating_add(1);
                summary.deallocated_bytes = summary.deallocated_bytes.saturating_add(*bytes);
            }
            Event::Realloc { new_bytes, .. } => {
                summary.realloc_events = summary.realloc_events.saturating_add(1);
                summary.reallocated_bytes = summary.reallocated_bytes.saturating_add(*new_bytes);
            }
            Event::SpanEnter { .. } | Event::SpanExit { .. } | Event::SpanDuration { .. } => {
                summary.span_events = summary.span_events.saturating_add(1);
            }
            Event::AsyncPoll { .. } => {
                summary.async_poll_events = summary.async_poll_events.saturating_add(1);
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::Recorder;

    fn sample_stream() -> Vec<u8> {
        let mut rec = Recorder::new(Vec::new());
        let alloc = rec.intern_label("alloc");
        let span = rec.intern_label("span");
        let poll = rec.intern_label("poll");
        rec.record_alloc(alloc, 128, 16, 10);
        rec.record_dealloc(alloc, 128, 20);
        rec.record_realloc(alloc, 128, 256, 16, 30);
        rec.record_span_enter(span, 1, 40);
        rec.record_span_exit(span, 1, 40, 5);
        rec.record_span_duration(span, 50, 7, 2);
        rec.record_async_poll(9, poll, 60, 3);
        rec.into_inner()
    }

    #[test]
    fn rejects_short_bad_magic_and_bad_version() {
        assert_eq!(
            decode_hwsm(&[]),
            Err(DecodeError::TruncatedHeader { len: 0 })
        );
        let mut bytes = sample_stream();
        bytes[0] = b'X';
        assert!(matches!(
            decode_hwsm(&bytes),
            Err(DecodeError::BadMagic { .. })
        ));
        let mut bytes = sample_stream();
        bytes[4] = 9;
        assert_eq!(
            decode_hwsm(&bytes),
            Err(DecodeError::UnsupportedVersion { version: 9 })
        );
    }

    #[test]
    fn decodes_all_event_kinds() {
        let decoded = decode_hwsm(&sample_stream()).expect("valid stream");
        assert_eq!(decoded.labels.len(), 3);
        assert_eq!(decoded.labels[0], (0, String::from("alloc")));
        assert_eq!(decoded.events.len(), 7);
        assert!(!decoded.truncated_tail);
        assert!(matches!(decoded.events[0], Event::Alloc { bytes: 128, .. }));
        assert!(matches!(
            decoded.events[4],
            Event::SpanExit { duration_ns: 5, .. }
        ));
        assert!(matches!(
            decoded.events[6],
            Event::AsyncPoll { task_id: 9, .. }
        ));
        let summary = summarize_hwsm(&sample_stream()).expect("summary");
        assert_eq!(summary.alloc_events, 1);
        assert_eq!(summary.dealloc_events, 1);
        assert_eq!(summary.realloc_events, 1);
        assert_eq!(summary.span_events, 3);
        assert_eq!(summary.async_poll_events, 1);
        assert_eq!(summary.allocated_bytes, 128);
        assert_eq!(summary.reallocated_bytes, 256);
    }

    #[test]
    fn tolerates_eof_truncated_tail() {
        let full = sample_stream();
        for cut in 1..8 {
            let partial = &full[..full.len() - cut];
            let decoded = decode_hwsm(partial).expect("truncated tail is tolerated");
            assert!(decoded.truncated_tail, "cut {cut} should truncate");
            assert_eq!(decoded.labels.len(), 3);
        }
        // Exact stream is not truncated.
        assert!(!decode_hwsm(&full).expect("full").truncated_tail);
    }

    #[test]
    fn rejects_unknown_tag() {
        let mut bytes = sample_stream();
        bytes.push(0xEE);
        assert!(matches!(
            decode_hwsm(&bytes),
            Err(DecodeError::UnknownTag { tag: 0xEE, .. })
        ));
    }
}
