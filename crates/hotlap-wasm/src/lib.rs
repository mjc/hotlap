//! Opt-in guest instrumentation for WebAssembly (`wasm32-*`) targets.
//!
//! This crate mirrors the standalone, zero-bloat design of `crates/hotlap-tokio`:
//! it is not part of the root workspace, has no runtime dependencies, and the
//! default build is pure `#![no_std]` + `alloc`. The optional `std` feature adds
//! host-side file sinks, a monotonic clock and `std::error::Error` impls.
//!
//! The wire format is `HWSM` v1: a 32-byte little-endian header, interned label
//! definitions, and fixed-size tagged records for allocator, span and async poll
//! events. Summary mode folds events into bounded histograms instead of growing
//! an event list, so guest memory stays constant.
//!
//! # Example
//!
//! ```
//! use hotlap_wasm::{decode_hwsm, Recorder};
//!
//! let mut recorder = Recorder::new(Vec::new());
//! let label = recorder.intern_label("work");
//! recorder.record_span_duration(label, 10, 25, 0);
//! let bytes = recorder.into_inner();
//!
//! let decoded = decode_hwsm(&bytes).expect("valid HWSM stream");
//! assert_eq!(decoded.labels.len(), 1);
//! assert_eq!(decoded.events.len(), 1);
//! assert!(!decoded.truncated_tail);
//! ```

#![no_std]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod alloc_ring;
pub mod allocator;
pub mod decoder;
pub mod format;
pub mod recorder;
#[cfg(feature = "std")]
pub mod std_support;
pub mod summary;

pub use alloc_ring::{AllocEvent, AllocKind, AllocRing};
pub use allocator::{AllocStats, SampledAlloc};
pub use decoder::{
    DecodeError, DecodedStream, Event, Header, StreamSummary, decode_hwsm, summarize_hwsm,
};
pub use format::{FLAG_SAMPLED_ALLOCS, FLAG_SUMMARY_MODE, HEADER_LEN, MAGIC, VERSION};
pub use recorder::{Recorder, Sink};
pub use summary::{BoundedSummary, HIST_BUCKETS, SummarySnapshot};

/// Monotonic nanosecond timestamp source.
///
/// The crate never reads a clock implicitly: callers pass timestamps to
/// [`Recorder`] methods, and allocator events use the function configured with
/// [`SampledAlloc::with_clock`].
pub trait Clock {
    /// Returns the current monotonic time in nanoseconds.
    fn now_ns(&self) -> u64;
}

/// A [`Clock`] that always returns the same value, useful for tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixedClock(pub u64);

impl Clock for FixedClock {
    fn now_ns(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn interns_labels_once() {
        let mut recorder = Recorder::new(Vec::new());
        let first = recorder.intern_label("alpha");
        let second = recorder.intern_label("alpha");
        let other = recorder.intern_label("beta");
        assert_eq!(first, second);
        assert_ne!(first, other);
        let decoded = decode_hwsm(&recorder.into_inner()).expect("valid stream");
        assert_eq!(
            decoded.labels,
            vec![
                (0, alloc::string::String::from("alpha")),
                (1, alloc::string::String::from("beta")),
            ]
        );
    }

    #[test]
    fn alloc_span_poll_roundtrip() {
        let mut recorder = Recorder::with_metadata(Vec::new(), 1_700_000_000_000_000_000, 1, 1);
        let label = recorder.intern_label("hot");
        recorder.record_alloc(label, 64, 8, 100);
        recorder.record_alloc_sampled(label, 128, 16, 110, 32);
        recorder.record_span_enter(label, 0, 200);
        recorder.record_span_exit(label, 0, 200, 15);
        recorder.record_async_poll(7, label, 300, 9);
        let bytes = recorder.into_inner();
        let decoded = decode_hwsm(&bytes).expect("valid stream");
        assert_eq!(decoded.header.base_unix_ns, 1_700_000_000_000_000_000);
        assert_eq!(decoded.header.tick_numer, 1);
        assert_eq!(decoded.events.len(), 5);
        assert_eq!(
            decoded.events[1],
            Event::Alloc {
                label_id: label,
                bytes: 128,
                align: 16,
                timestamp_ns: 110,
                stride: 32,
            }
        );
        assert_eq!(
            decoded.events[4],
            Event::AsyncPoll {
                task_id: 7,
                label_id: label,
                start_ns: 300,
                duration_ns: 9,
            }
        );
    }

    #[test]
    fn summary_mode_is_bounded_and_flagged() {
        let mut recorder = Recorder::new(Vec::new());
        recorder.set_summary_mode(true);
        for i in 0..1_000_u64 {
            recorder.record_alloc(0, i % 10, 8, i);
            recorder.record_async_poll(1, 0, i, i % 7);
        }
        recorder.finish();
        let bytes = recorder.into_inner();
        let decoded = decode_hwsm(&bytes).expect("valid stream");
        assert_eq!(decoded.header.flags & FLAG_SUMMARY_MODE, FLAG_SUMMARY_MODE);
        assert!(decoded.events.is_empty(), "summary mode writes no events");
        let summary = decoded.summary.expect("summary record");
        assert_eq!(summary.alloc_bytes.alloc_count, 1_000);
        assert_eq!(summary.alloc_bytes.count, 1_000);
        assert_eq!(summary.latency_ns.count, 1_000);
        assert!(summary.latency_ns.max < 7);
    }

    #[test]
    fn fixed_clock_is_usable() {
        assert_eq!(FixedClock(12).now_ns(), 12);
    }
}
