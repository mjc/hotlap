//! Deterministic WebAssembly control workload for Hot Lap WASM fixtures.
//!
//! The crate is dependency free and contains no unsafe code. Build it for a
//! WebAssembly target when the toolchain has one installed:
//!
//! ```text
//! cargo build --release --target wasm32-wasip2
//! cargo build --release --target wasm32-unknown-unknown
//! ```
//!
//! `std::thread::sleep` lowers to WASI `poll_oneoff` on `wasm32-wasip2`. The
//! `wasm32-unknown-unknown` target has neither a clock nor threads, so the wait
//! falls back to a bounded spin with the same work count.
//!
//! Every entrypoint is deterministic: identical arguments produce identical
//! results on native hosts and on WebAssembly. Pointer addresses are never
//! observed or returned, so allocation results do not depend on the allocator.

use std::hint::black_box;

pub const CPU_SEED: u64 = 1;
pub const CPU_ROUNDS: u32 = 521;
pub const ALLOC_ROUNDS: u32 = 512;
pub const RETAINED_CHUNKS: usize = 8;
pub const RETAINED_CHUNK_BYTES: usize = 4096;
pub const WAIT_MILLIS: u32 = 2;

/// xorshift64* multiplier used by Hot Lap benchmark workloads.
pub const XORSHIFT_MULTIPLIER: u64 = 0x2545_f491_4f6c_dd1d;

/// Deterministic CPU loop shared with the Hot Lap workload fixtures.
#[inline(never)]
pub fn cpu_loop(mut value: u64, rounds: u32) -> u64 {
    for _ in 0..rounds {
        value ^= value >> 12;
        value ^= value << 25;
        value ^= value >> 27;
        value = value.wrapping_mul(XORSHIFT_MULTIPLIER);
    }
    black_box(value)
}

/// Generic callee that is always inlined into its caller.
#[inline(always)]
fn fold_generic<T: Copy + Into<u64>>(mut accumulator: u64, values: &[T]) -> u64 {
    for &value in values {
        accumulator = accumulator.rotate_left(7) ^ value.into();
        accumulator = accumulator.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    accumulator
}

/// Runs the inlined generic helper for two monomorphizations.
#[inline(never)]
pub fn generic_callee(seed: u64, rounds: u32) -> u64 {
    let limit = u8::try_from(rounds % 251).expect("rounds % 251 fits in u8");
    let bytes: Vec<u8> = (0..=limit).collect();
    let words: Vec<u16> = bytes.iter().map(|&byte| u16::from(byte) << 3).collect();
    fold_generic(fold_generic(seed, &bytes), &words)
}

/// Result of the `Vec` growth and retained buffer scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocationReport {
    pub checksum: u64,
    pub retained_bytes: usize,
    pub peak_capacity: usize,
    pub growth_steps: u32,
}

/// Grows a reused `Vec` while a separate buffer stays alive.
///
/// On WebAssembly the growth goes through the guest allocator, which calls
/// `memory.grow` when the linear memory cannot satisfy the request. Capacity is
/// reported but never folded into the checksum, because allocators may grow
/// differently.
#[inline(never)]
pub fn allocate_and_retain(rounds: u32) -> AllocationReport {
    let retained: Vec<Vec<u8>> = (0..RETAINED_CHUNKS)
        .map(|chunk| {
            let byte = u8::try_from(chunk % 251).expect("chunk index fits in u8");
            vec![byte; RETAINED_CHUNK_BYTES]
        })
        .collect();
    let mut buffer: Vec<u8> = Vec::new();
    let mut checksum = 0_u64;
    let mut peak_capacity = 0;
    let mut growth_steps = 0;
    for round in 0..rounds {
        let len = usize::try_from(round % 1024).expect("u32 fits in usize") + 1;
        let byte = u8::try_from(round % 251).expect("round fits in u8");
        buffer.extend(std::iter::repeat_n(byte, len));
        if buffer.capacity() > peak_capacity {
            peak_capacity = buffer.capacity();
            growth_steps += 1;
        }
        checksum = checksum.rotate_left(5) ^ u64::from(black_box(buffer[len - 1]));
        buffer.clear();
    }
    let retained_bytes = retained.iter().map(Vec::len).sum();
    black_box(&retained);
    AllocationReport {
        checksum,
        retained_bytes,
        peak_capacity,
        growth_steps,
    }
}

/// Timed wait. WASI targets lower this to `poll_oneoff` through std.
#[cfg(any(not(target_family = "wasm"), target_os = "wasi"))]
#[inline(never)]
pub fn wait(millis: u32) {
    std::thread::sleep(std::time::Duration::from_millis(u64::from(millis)));
}

/// Timed wait fallback for targets without a clock or threads.
#[cfg(all(target_family = "wasm", not(target_os = "wasi")))]
#[inline(never)]
pub fn wait(millis: u32) {
    let spins = millis.saturating_mul(2_000);
    let mut value = 0x9e37_79b9_u64;
    for _ in 0..spins {
        value = value.rotate_left(5) ^ 0x2545_f491;
    }
    black_box(value);
}

/// Combined deterministic checksum over the CPU, generic and allocation work.
#[inline(never)]
pub fn control_checksum() -> u64 {
    let allocation = allocate_and_retain(ALLOC_ROUNDS);
    let cpu = cpu_loop(CPU_SEED, CPU_ROUNDS);
    let generic = generic_callee(CPU_SEED, CPU_ROUNDS);
    cpu.rotate_left(1)
        ^ generic.rotate_left(17)
        ^ allocation.checksum
        ^ u64::try_from(allocation.retained_bytes).expect("retained bytes fit in u64")
}

/// Host-callable entrypoint: deterministic CPU loop.
#[no_mangle]
pub extern "C" fn hotlap_control_cpu(seed: u64, rounds: u32) -> u64 {
    cpu_loop(seed, rounds)
}

/// Host-callable entrypoint: inlined generic callee.
#[no_mangle]
pub extern "C" fn hotlap_control_generic(seed: u64, rounds: u32) -> u64 {
    generic_callee(seed, rounds)
}

/// Host-callable entrypoint: `Vec` growth with a retained buffer.
#[no_mangle]
pub extern "C" fn hotlap_control_alloc(rounds: u32) -> u64 {
    allocate_and_retain(rounds).checksum
}

/// Host-callable entrypoint: timed wait.
#[no_mangle]
pub extern "C" fn hotlap_control_wait(millis: u32) {
    wait(millis);
}

/// Host-callable entrypoint: combined checksum.
#[no_mangle]
pub extern "C" fn hotlap_control_checksum() -> u64 {
    control_checksum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_loop_is_deterministic() {
        assert_eq!(
            cpu_loop(CPU_SEED, CPU_ROUNDS),
            cpu_loop(CPU_SEED, CPU_ROUNDS)
        );
        assert_ne!(
            cpu_loop(CPU_SEED, CPU_ROUNDS),
            cpu_loop(CPU_SEED + 1, CPU_ROUNDS)
        );
    }

    #[test]
    fn generic_callee_is_deterministic() {
        assert_eq!(
            generic_callee(CPU_SEED, CPU_ROUNDS),
            generic_callee(CPU_SEED, CPU_ROUNDS)
        );
    }

    #[test]
    fn allocation_retains_its_buffers_and_reuses_capacity() {
        let report = allocate_and_retain(ALLOC_ROUNDS);
        assert_eq!(
            report.retained_bytes,
            RETAINED_CHUNKS * RETAINED_CHUNK_BYTES
        );
        assert!(report.peak_capacity >= 512);
        assert!(report.growth_steps > 1);
        assert_eq!(report, allocate_and_retain(ALLOC_ROUNDS));
    }

    #[test]
    fn control_checksum_matches_the_native_golden() {
        assert_eq!(control_checksum(), 14_637_778_949_502_720_164);
    }
}
