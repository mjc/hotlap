//! Wire format constants for the compact `HWSM` v1 stream.
//!
//! The stream mirrors the `HSTL` conventions used by `crates/hotlap-tokio`: a fixed
//! 32-byte little-endian header followed by append-only tagged records. Labels are
//! interned once and referenced by `u32` id; every non-label record is a fixed-size
//! little-endian payload so a decoder can skip or truncate at record boundaries.

/// Stream magic (`HWSM`: Hotlap WebAssembly Summary/Instrumentation).
pub const MAGIC: [u8; 4] = *b"HWSM";

/// Current stream version.
pub const VERSION: u8 = 1;

/// Header length in bytes.
pub const HEADER_LEN: usize = 32;

/// Header flag: the producer folds events into bounded summaries.
pub const FLAG_SUMMARY_MODE: u8 = 1 << 0;

/// Header flag: allocator events are sampled rather than exhaustive.
pub const FLAG_SAMPLED_ALLOCS: u8 = 1 << 1;

/// Interned label definition: `[tag u8][id u32][len u16][utf8 bytes]`.
pub const TAG_LABEL_DEF: u8 = 1;
/// Allocation: `[tag][label u32][bytes u64][align u32][timestamp_ns u64]`.
pub const TAG_ALLOC: u8 = 2;
/// Deallocation: `[tag][label u32][bytes u64][timestamp_ns u64]`.
pub const TAG_DEALLOC: u8 = 3;
/// Reallocation: `[tag][label u32][old_bytes u64][new_bytes u64][align u32][timestamp_ns u64]`.
pub const TAG_REALLOC: u8 = 4;
/// Sampled allocation: `[tag][label u32][bytes u64][align u32][timestamp_ns u64][stride u32]`.
pub const TAG_ALLOC_SAMPLED: u8 = 5;
/// Span enter: `[tag][label u32][depth u32][start_ns u64]`.
pub const TAG_SPAN_ENTER: u8 = 6;
/// Span exit: `[tag][label u32][depth u32][start_ns u64][duration_ns u64]`.
pub const TAG_SPAN_EXIT: u8 = 7;
/// Span duration: `[tag][label u32][start_ns u64][duration_ns u64][depth u32]`.
pub const TAG_SPAN_DURATION: u8 = 8;
/// Async poll: `[tag][task_id u64][label u32][start_ns u64][duration_ns u64]`.
pub const TAG_ASYNC_POLL: u8 = 9;
/// Bounded summary snapshot (see [`crate::summary`]).
pub const TAG_SUMMARY: u8 = 10;

/// Fixed prefix of a label definition before the UTF-8 payload.
pub const LABEL_HEADER_LEN: usize = 7;

/// Encoded length of [`TAG_ALLOC`].
pub const ALLOC_RECORD_LEN: usize = 25;
/// Encoded length of [`TAG_DEALLOC`].
pub const DEALLOC_RECORD_LEN: usize = 21;
/// Encoded length of [`TAG_REALLOC`].
pub const REALLOC_RECORD_LEN: usize = 33;
/// Encoded length of [`TAG_ALLOC_SAMPLED`].
pub const ALLOC_SAMPLED_RECORD_LEN: usize = 29;
/// Encoded length of [`TAG_SPAN_ENTER`].
pub const SPAN_ENTER_RECORD_LEN: usize = 17;
/// Encoded length of [`TAG_SPAN_EXIT`].
pub const SPAN_EXIT_RECORD_LEN: usize = 25;
/// Encoded length of [`TAG_SPAN_DURATION`].
pub const SPAN_DURATION_RECORD_LEN: usize = 25;
/// Encoded length of [`TAG_ASYNC_POLL`].
pub const ASYNC_POLL_RECORD_LEN: usize = 29;

/// Writes the 32-byte header into `out`.
///
/// Layout: `magic[4] | version[1] | flags[1] | reserved[2] | base_unix_ns[16] |
/// tick_numer[4] | tick_denom[4]`.
pub fn write_header(
    out: &mut [u8; HEADER_LEN],
    flags: u8,
    base_unix_ns: u128,
    tick_numer: u32,
    tick_denom: u32,
) {
    out[0..4].copy_from_slice(&MAGIC);
    out[4] = VERSION;
    out[5] = flags;
    out[6..8].fill(0);
    out[8..24].copy_from_slice(&base_unix_ns.to_le_bytes());
    out[24..28].copy_from_slice(&tick_numer.to_le_bytes());
    out[28..32].copy_from_slice(&tick_denom.to_le_bytes());
}
