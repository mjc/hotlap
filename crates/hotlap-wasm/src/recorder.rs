//! Append-only `HWSM` encoder.
//!
//! [`Recorder`] owns a [`Sink`], interns labels, and writes fixed-size
//! little-endian records. It works in `no_std` + `alloc`; the optional `std`
//! feature adds file-backed sinks in [`crate::std_support`].

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::alloc_ring::{AllocKind, AllocRing};
use crate::format;
use crate::summary::SummarySnapshot;

/// Destination for encoded bytes.
pub trait Sink {
    /// Appends `bytes` to the sink.
    fn write_all(&mut self, bytes: &[u8]);
}

impl Sink for Vec<u8> {
    fn write_all(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

impl<T: Sink + ?Sized> Sink for &mut T {
    fn write_all(&mut self, bytes: &[u8]) {
        (**self).write_all(bytes);
    }
}

/// Truncates a label to the `u16` length field on a UTF-8 boundary.
fn clamp_label(label: &str) -> &str {
    if u16::try_from(label.len()).is_ok() {
        return label;
    }
    let mut end = usize::from(u16::MAX);
    while end > 0 && !label.is_char_boundary(end) {
        end -= 1;
    }
    &label[..end]
}

/// Encodes `HWSM` v1 records into an arbitrary [`Sink`].
pub struct Recorder<S: Sink> {
    sink: S,
    labels: BTreeMap<Box<str>, u32>,
    next_label: u32,
    started: bool,
    flags: u8,
    base_unix_ns: u128,
    tick_numer: u32,
    tick_denom: u32,
    summary_mode: bool,
    summary: SummarySnapshot,
}

impl<S: Sink> Recorder<S> {
    /// Creates a recorder with no timestamp metadata.
    pub fn new(sink: S) -> Self {
        Self::with_metadata(sink, 0, 1, 1)
    }

    /// Creates a recorder carrying a base wall-clock time and tick ratio.
    ///
    /// The header is written lazily on the first record so flags set before
    /// then (for example via [`Recorder::set_summary_mode`]) are included.
    pub fn with_metadata(sink: S, base_unix_ns: u128, tick_numer: u32, tick_denom: u32) -> Self {
        Self {
            sink,
            labels: BTreeMap::new(),
            next_label: 0,
            started: false,
            flags: 0,
            base_unix_ns,
            tick_numer,
            tick_denom,
            summary_mode: false,
            summary: SummarySnapshot::new(),
        }
    }

    /// Enables bounded-memory summary mode.
    ///
    /// While enabled, event records are folded into [`Recorder::summary`]
    /// instead of being written, and [`Recorder::finish`] emits one fixed-size
    /// summary record. Call before the first record to also set the header flag.
    pub fn set_summary_mode(&mut self, enabled: bool) {
        self.summary_mode = enabled;
        if enabled {
            self.flags |= format::FLAG_SUMMARY_MODE;
        } else {
            self.flags &= !format::FLAG_SUMMARY_MODE;
        }
    }

    /// Returns true when summary mode is enabled.
    #[must_use]
    pub const fn summary_mode(&self) -> bool {
        self.summary_mode
    }

    /// Returns the bounded summaries accumulated so far.
    #[must_use]
    pub const fn summary(&self) -> &SummarySnapshot {
        &self.summary
    }

    /// Writes the stream header if it has not been written yet.
    pub fn start(&mut self) {
        if self.started {
            return;
        }
        let mut header = [0_u8; format::HEADER_LEN];
        format::write_header(
            &mut header,
            self.flags,
            self.base_unix_ns,
            self.tick_numer,
            self.tick_denom,
        );
        self.sink.write_all(&header);
        self.started = true;
    }

    /// Interns `label`, emitting a definition record the first time it is seen.
    ///
    /// Labels longer than `u16::MAX` bytes are truncated on a UTF-8 boundary.
    /// The `u32` id space saturates at `u32::MAX`.
    pub fn intern_label(&mut self, label: &str) -> u32 {
        self.start();
        let label = clamp_label(label);
        if let Some(&id) = self.labels.get(label) {
            return id;
        }
        let id = self.next_label;
        self.next_label = self.next_label.saturating_add(1);
        let len = u16::try_from(label.len()).unwrap_or(u16::MAX);
        let mut header = [0_u8; format::LABEL_HEADER_LEN];
        header[0] = format::TAG_LABEL_DEF;
        header[1..5].copy_from_slice(&id.to_le_bytes());
        header[5..7].copy_from_slice(&len.to_le_bytes());
        self.sink.write_all(&header);
        self.sink.write_all(label.as_bytes());
        self.labels.insert(Box::from(label), id);
        id
    }

    fn write_record(&mut self, record: &[u8]) {
        self.start();
        self.sink.write_all(record);
    }

    /// Records an allocation.
    pub fn record_alloc(&mut self, label_id: u32, bytes: u64, align: u32, timestamp_ns: u64) {
        if self.summary_mode {
            self.start();
            self.summary.alloc_bytes.record_alloc(bytes);
            return;
        }
        let mut rec = [0_u8; format::ALLOC_RECORD_LEN];
        rec[0] = format::TAG_ALLOC;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&bytes.to_le_bytes());
        rec[13..17].copy_from_slice(&align.to_le_bytes());
        rec[17..25].copy_from_slice(&timestamp_ns.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records a sampled allocation and the sampling stride that produced it.
    pub fn record_alloc_sampled(
        &mut self,
        label_id: u32,
        bytes: u64,
        align: u32,
        timestamp_ns: u64,
        stride: u32,
    ) {
        if self.summary_mode {
            self.start();
            self.summary.alloc_bytes.record_alloc(bytes);
            return;
        }
        let mut rec = [0_u8; format::ALLOC_SAMPLED_RECORD_LEN];
        rec[0] = format::TAG_ALLOC_SAMPLED;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&bytes.to_le_bytes());
        rec[13..17].copy_from_slice(&align.to_le_bytes());
        rec[17..25].copy_from_slice(&timestamp_ns.to_le_bytes());
        rec[25..29].copy_from_slice(&stride.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records a deallocation.
    pub fn record_dealloc(&mut self, label_id: u32, bytes: u64, timestamp_ns: u64) {
        if self.summary_mode {
            self.start();
            self.summary.alloc_bytes.record_dealloc(bytes);
            return;
        }
        let mut rec = [0_u8; format::DEALLOC_RECORD_LEN];
        rec[0] = format::TAG_DEALLOC;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&bytes.to_le_bytes());
        rec[13..21].copy_from_slice(&timestamp_ns.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records a reallocation.
    pub fn record_realloc(
        &mut self,
        label_id: u32,
        old_bytes: u64,
        new_bytes: u64,
        align: u32,
        timestamp_ns: u64,
    ) {
        if self.summary_mode {
            self.start();
            self.summary
                .alloc_bytes
                .record_realloc(old_bytes, new_bytes);
            return;
        }
        let mut rec = [0_u8; format::REALLOC_RECORD_LEN];
        rec[0] = format::TAG_REALLOC;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&old_bytes.to_le_bytes());
        rec[13..21].copy_from_slice(&new_bytes.to_le_bytes());
        rec[21..25].copy_from_slice(&align.to_le_bytes());
        rec[25..33].copy_from_slice(&timestamp_ns.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records a span entry.
    pub fn record_span_enter(&mut self, label_id: u32, depth: u32, start_ns: u64) {
        if self.summary_mode {
            self.start();
            return;
        }
        let mut rec = [0_u8; format::SPAN_ENTER_RECORD_LEN];
        rec[0] = format::TAG_SPAN_ENTER;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..9].copy_from_slice(&depth.to_le_bytes());
        rec[9..17].copy_from_slice(&start_ns.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records a span exit with its measured duration.
    pub fn record_span_exit(&mut self, label_id: u32, depth: u32, start_ns: u64, duration_ns: u64) {
        if self.summary_mode {
            self.start();
            self.summary.latency_ns.record(duration_ns);
            return;
        }
        let mut rec = [0_u8; format::SPAN_EXIT_RECORD_LEN];
        rec[0] = format::TAG_SPAN_EXIT;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..9].copy_from_slice(&depth.to_le_bytes());
        rec[9..17].copy_from_slice(&start_ns.to_le_bytes());
        rec[17..25].copy_from_slice(&duration_ns.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records a standalone span duration.
    pub fn record_span_duration(
        &mut self,
        label_id: u32,
        start_ns: u64,
        duration_ns: u64,
        depth: u32,
    ) {
        if self.summary_mode {
            self.start();
            self.summary.latency_ns.record(duration_ns);
            return;
        }
        let mut rec = [0_u8; format::SPAN_DURATION_RECORD_LEN];
        rec[0] = format::TAG_SPAN_DURATION;
        rec[1..5].copy_from_slice(&label_id.to_le_bytes());
        rec[5..13].copy_from_slice(&start_ns.to_le_bytes());
        rec[13..21].copy_from_slice(&duration_ns.to_le_bytes());
        rec[21..25].copy_from_slice(&depth.to_le_bytes());
        self.write_record(&rec);
    }

    /// Records an async task poll interval.
    pub fn record_async_poll(
        &mut self,
        task_id: u64,
        label_id: u32,
        start_ns: u64,
        duration_ns: u64,
    ) {
        if self.summary_mode {
            self.start();
            self.summary.latency_ns.record(duration_ns);
            return;
        }
        let mut rec = [0_u8; format::ASYNC_POLL_RECORD_LEN];
        rec[0] = format::TAG_ASYNC_POLL;
        rec[1..9].copy_from_slice(&task_id.to_le_bytes());
        rec[9..13].copy_from_slice(&label_id.to_le_bytes());
        rec[13..21].copy_from_slice(&start_ns.to_le_bytes());
        rec[21..29].copy_from_slice(&duration_ns.to_le_bytes());
        self.write_record(&rec);
    }

    /// Drains queued allocator events, returning how many were consumed.
    pub fn drain_alloc_ring<const CAP: usize>(&mut self, ring: &AllocRing<CAP>) -> usize {
        let mut drained = 0;
        while let Some(event) = ring.pop() {
            match event.kind {
                AllocKind::Alloc => self.record_alloc(
                    event.label_id,
                    event.new_bytes,
                    event.align,
                    event.timestamp_ns,
                ),
                AllocKind::Dealloc => {
                    self.record_dealloc(event.label_id, event.new_bytes, event.timestamp_ns);
                }
                AllocKind::Realloc => self.record_realloc(
                    event.label_id,
                    event.old_bytes,
                    event.new_bytes,
                    event.align,
                    event.timestamp_ns,
                ),
            }
            drained += 1;
        }
        drained
    }

    /// Emits the summary record when summary mode is enabled.
    pub fn finish(&mut self) {
        if !self.summary_mode {
            return;
        }
        self.start();
        let record = self.summary.encode_record();
        self.sink.write_all(&record);
    }

    /// Consumes the recorder, returning the underlying sink.
    pub fn into_inner(self) -> S {
        self.sink
    }
}
