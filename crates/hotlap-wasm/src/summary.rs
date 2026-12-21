//! Bounded-memory histograms and summary snapshots.
//!
//! Summary mode keeps a fixed amount of state regardless of event count: a
//! logarithmic histogram with [`HIST_BUCKETS`] buckets plus saturating counters
//! and `min`/`max`/`sum`/`count` aggregates. Nothing grows with the number of
//! recorded samples.

use alloc::vec::Vec;

use crate::format;

/// Number of histogram buckets.
pub const HIST_BUCKETS: usize = 32;

/// Encoded bytes of one [`BoundedSummary`] payload (without the record tag).
pub const SUMMARY_PAYLOAD_LEN: usize = 7 * 8 + HIST_BUCKETS * 4;

/// Encoded length of a [`SummarySnapshot`] record including the tag byte.
pub const SUMMARY_RECORD_LEN: usize = 1 + 2 * SUMMARY_PAYLOAD_LEN;

/// Maps a value to a histogram bucket.
///
/// Bucket `0` holds zero, bucket `n` holds values whose highest set bit is
/// `n - 1`, and the last bucket is a saturating overflow bucket.
#[must_use]
pub const fn bucket_index(value: u64) -> usize {
    if value == 0 {
        return 0;
    }
    let idx = (u64::BITS - value.leading_zeros()) as usize;
    if idx >= HIST_BUCKETS {
        HIST_BUCKETS - 1
    } else {
        idx
    }
}

/// Fixed-size aggregate over a stream of `u64` samples.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedSummary {
    /// Number of allocation samples folded in.
    pub alloc_count: u64,
    /// Number of deallocation samples folded in.
    pub dealloc_count: u64,
    /// Number of reallocation samples folded in.
    pub realloc_count: u64,
    /// Total number of samples in the histogram.
    pub count: u64,
    /// Saturating sum of all sample values.
    pub sum: u64,
    /// Smallest sample (0 when empty).
    pub min: u64,
    /// Largest sample (0 when empty).
    pub max: u64,
    /// Logarithmic histogram, see [`bucket_index`].
    pub buckets: [u32; HIST_BUCKETS],
}

impl BoundedSummary {
    /// Creates an empty summary.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            alloc_count: 0,
            dealloc_count: 0,
            realloc_count: 0,
            count: 0,
            sum: 0,
            min: 0,
            max: 0,
            buckets: [0; HIST_BUCKETS],
        }
    }

    /// Returns true when no sample has been recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Folds one generic sample into the histogram.
    pub fn record(&mut self, value: u64) {
        if self.count == 0 || value < self.min {
            self.min = value;
        }
        if value > self.max {
            self.max = value;
        }
        self.count = self.count.saturating_add(1);
        self.sum = self.sum.saturating_add(value);
        let idx = bucket_index(value);
        self.buckets[idx] = self.buckets[idx].saturating_add(1);
    }

    /// Folds one allocation size into the histogram.
    pub fn record_alloc(&mut self, bytes: u64) {
        self.alloc_count = self.alloc_count.saturating_add(1);
        self.record(bytes);
    }

    /// Folds one deallocation size into the histogram.
    pub fn record_dealloc(&mut self, bytes: u64) {
        self.dealloc_count = self.dealloc_count.saturating_add(1);
        self.record(bytes);
    }

    /// Folds one reallocation into the histogram, sampling the new size.
    pub fn record_realloc(&mut self, old_bytes: u64, new_bytes: u64) {
        self.realloc_count = self.realloc_count.saturating_add(1);
        self.record(old_bytes);
        self.record(new_bytes);
    }

    /// Merges `other` into `self` with saturating arithmetic.
    pub fn merge(&mut self, other: &Self) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 || other.min < self.min {
            self.min = other.min;
        }
        if other.max > self.max {
            self.max = other.max;
        }
        self.alloc_count = self.alloc_count.saturating_add(other.alloc_count);
        self.dealloc_count = self.dealloc_count.saturating_add(other.dealloc_count);
        self.realloc_count = self.realloc_count.saturating_add(other.realloc_count);
        self.count = self.count.saturating_add(other.count);
        self.sum = self.sum.saturating_add(other.sum);
        for (dst, src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst = dst.saturating_add(*src);
        }
    }

    fn encode_into(&self, out: &mut [u8]) {
        let fields = [
            self.alloc_count,
            self.dealloc_count,
            self.realloc_count,
            self.count,
            self.sum,
            self.min,
            self.max,
        ];
        let mut pos = 0;
        for field in fields {
            out[pos..pos + 8].copy_from_slice(&field.to_le_bytes());
            pos += 8;
        }
        for bucket in self.buckets {
            out[pos..pos + 4].copy_from_slice(&bucket.to_le_bytes());
            pos += 4;
        }
    }

    fn decode_from(input: &[u8]) -> Option<Self> {
        if input.len() < SUMMARY_PAYLOAD_LEN {
            return None;
        }
        let read_u64 = |offset: usize| {
            let mut raw = [0_u8; 8];
            raw.copy_from_slice(&input[offset..offset + 8]);
            u64::from_le_bytes(raw)
        };
        let mut buckets = [0_u32; HIST_BUCKETS];
        let mut pos = 7 * 8;
        for bucket in &mut buckets {
            let mut raw = [0_u8; 4];
            raw.copy_from_slice(&input[pos..pos + 4]);
            *bucket = u32::from_le_bytes(raw);
            pos += 4;
        }
        Some(Self {
            alloc_count: read_u64(0),
            dealloc_count: read_u64(8),
            realloc_count: read_u64(16),
            count: read_u64(24),
            sum: read_u64(32),
            min: read_u64(40),
            max: read_u64(48),
            buckets,
        })
    }
}

impl Default for BoundedSummary {
    fn default() -> Self {
        Self::new()
    }
}

/// Pair of bounded summaries emitted by summary mode: allocation sizes and
/// span/async-poll durations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummarySnapshot {
    /// Allocation/deallocation/reallocation sizes in bytes.
    pub alloc_bytes: BoundedSummary,
    /// Span and async poll durations in nanoseconds.
    pub latency_ns: BoundedSummary,
}

impl SummarySnapshot {
    /// Creates an empty snapshot.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            alloc_bytes: BoundedSummary::new(),
            latency_ns: BoundedSummary::new(),
        }
    }

    /// Returns true when both summaries are empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.alloc_bytes.is_empty() && self.latency_ns.is_empty()
    }

    /// Encodes the snapshot as a complete `TAG_SUMMARY` record.
    #[must_use]
    pub fn encode_record(&self) -> [u8; SUMMARY_RECORD_LEN] {
        let mut out = [0_u8; SUMMARY_RECORD_LEN];
        out[0] = format::TAG_SUMMARY;
        self.alloc_bytes
            .encode_into(&mut out[1..=SUMMARY_PAYLOAD_LEN]);
        self.latency_ns
            .encode_into(&mut out[1 + SUMMARY_PAYLOAD_LEN..]);
        out
    }

    /// Decodes the record body (everything after the tag byte).
    #[must_use]
    pub fn decode_body(body: &[u8]) -> Option<Self> {
        if body.len() < 2 * SUMMARY_PAYLOAD_LEN {
            return None;
        }
        Some(Self {
            alloc_bytes: BoundedSummary::decode_from(&body[..SUMMARY_PAYLOAD_LEN])?,
            latency_ns: BoundedSummary::decode_from(
                &body[SUMMARY_PAYLOAD_LEN..2 * SUMMARY_PAYLOAD_LEN],
            )?,
        })
    }
}

/// Convenience wrapper so callers can collect summary bytes directly.
#[must_use]
pub fn encode_summary(snapshot: &SummarySnapshot) -> Vec<u8> {
    snapshot.encode_record().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_index_is_monotonic_and_bounded() {
        assert_eq!(bucket_index(0), 0);
        assert_eq!(bucket_index(1), 1);
        assert_eq!(bucket_index(2), 2);
        assert_eq!(bucket_index(u64::MAX), HIST_BUCKETS - 1);
        let mut last = 0;
        for value in [1_u64, 7, 31, 32, 33, 1024, 1 << 40, u64::MAX] {
            let idx = bucket_index(value);
            assert!(idx >= last);
            assert!(idx < HIST_BUCKETS);
            last = idx;
        }
    }

    #[test]
    fn summary_roundtrip() {
        let mut snapshot = SummarySnapshot::new();
        snapshot.alloc_bytes.record_alloc(64);
        snapshot.alloc_bytes.record_dealloc(32);
        snapshot.latency_ns.record(1_500);
        snapshot.latency_ns.record(2_500);
        let bytes = snapshot.encode_record();
        assert_eq!(bytes[0], format::TAG_SUMMARY);
        let decoded = SummarySnapshot::decode_body(&bytes[1..]).expect("summary decodes");
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.alloc_bytes.count, 2);
        assert_eq!(decoded.alloc_bytes.sum, 96);
        assert_eq!(decoded.alloc_bytes.min, 32);
        assert_eq!(decoded.alloc_bytes.max, 64);
        assert_eq!(decoded.latency_ns.count, 2);
        assert_eq!(decoded.latency_ns.sum, 4_000);
    }
}
