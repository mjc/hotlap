//! Sampling global-allocator wrapper.
//!
//! [`SampledAlloc`] forwards every operation to an inner [`GlobalAlloc`] and,
//! every `stride`-th call, pushes a compact event into an [`AllocRing`]. The
//! recording path only touches atomics, so it can never allocate; an atomic
//! re-entrancy guard additionally makes nested recording impossible if the
//! ring or clock ever grows an allocating side effect.

use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::alloc_ring::{AllocEvent, AllocKind, AllocRing};

const fn zero_timestamp() -> u64 {
    0
}

/// Snapshot of an allocator's sampling counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocStats {
    /// Total forwarded allocation operations.
    pub calls: u64,
    /// Events successfully queued.
    pub recorded: u64,
    /// Events dropped because the ring was full.
    pub dropped: u64,
    /// Events skipped because the re-entrancy guard was already held.
    pub skipped_reentrant: u64,
}

/// Sampling wrapper around a [`GlobalAlloc`].
///
/// `A` is the wrapped allocator and `CAP` the ring capacity. Events reference a
/// caller-defined site id (see [`SampledAlloc::set_site`]) and a pluggable
/// timestamp function (see [`SampledAlloc::with_clock`]).
pub struct SampledAlloc<'a, A: GlobalAlloc, const CAP: usize = 256> {
    inner: A,
    ring: &'a AllocRing<CAP>,
    stride: AtomicUsize,
    calls: AtomicU64,
    recorded: AtomicU64,
    dropped: AtomicU64,
    skipped_reentrant: AtomicU64,
    guard: AtomicBool,
    site: AtomicU32,
    clock: fn() -> u64,
}

impl<'a, A: GlobalAlloc, const CAP: usize> SampledAlloc<'a, A, CAP> {
    /// Wraps `inner`, recording every `stride`-th operation into `ring`.
    ///
    /// A `stride` of 0 is treated as 1. The timestamp source defaults to zero.
    pub const fn new(inner: A, ring: &'a AllocRing<CAP>, stride: usize) -> Self {
        Self {
            inner,
            ring,
            stride: AtomicUsize::new(stride),
            calls: AtomicU64::new(0),
            recorded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            skipped_reentrant: AtomicU64::new(0),
            guard: AtomicBool::new(false),
            site: AtomicU32::new(0),
            clock: zero_timestamp,
        }
    }

    /// Sets the timestamp source used for recorded events.
    #[must_use]
    pub const fn with_clock(mut self, clock: fn() -> u64) -> Self {
        self.clock = clock;
        self
    }

    /// Updates the sampling stride (0 is treated as 1).
    pub fn set_stride(&self, stride: usize) {
        self.stride.store(stride, Ordering::Relaxed);
    }

    /// Updates the site/label id attached to recorded events.
    pub fn set_site(&self, site: u32) {
        self.site.store(site, Ordering::Relaxed);
    }

    /// Returns the current sampling counters.
    #[must_use]
    pub fn stats(&self) -> AllocStats {
        AllocStats {
            calls: self.calls.load(Ordering::Relaxed),
            recorded: self.recorded.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            skipped_reentrant: self.skipped_reentrant.load(Ordering::Relaxed),
        }
    }

    /// Returns a reference to the wrapped allocator.
    #[must_use]
    pub const fn inner(&self) -> &A {
        &self.inner
    }

    fn maybe_record(&self, kind: AllocKind, old_bytes: u64, new_bytes: u64, align: u32) {
        let call = self.calls.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let stride = self.stride.load(Ordering::Relaxed).max(1) as u64;
        if call % stride != 0 {
            return;
        }
        if self
            .guard
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.skipped_reentrant.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let event = AllocEvent {
            kind,
            label_id: self.site.load(Ordering::Relaxed),
            old_bytes,
            new_bytes,
            align,
            timestamp_ns: (self.clock)(),
        };
        if self.ring.push(event) {
            self.recorded.fetch_add(1, Ordering::Relaxed);
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.guard.store(false, Ordering::Release);
    }
}

// SAFETY: every operation forwards the caller's pointer/layout contract to the
// wrapped allocator unchanged. The wrapper never fabricates or frees pointers
// itself; recording only touches atomics and the pre-allocated ring.
unsafe impl<A: GlobalAlloc, const CAP: usize> GlobalAlloc for SampledAlloc<'_, A, CAP> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` is forwarded unchanged from our caller.
        let ptr = unsafe { self.inner.alloc(layout) };
        if !ptr.is_null() {
            self.maybe_record(
                AllocKind::Alloc,
                0,
                u64::try_from(layout.size()).unwrap_or(u64::MAX),
                u32::try_from(layout.align()).unwrap_or(u32::MAX),
            );
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` come from our caller's allocation contract.
        unsafe { self.inner.dealloc(ptr, layout) };
        self.maybe_record(
            AllocKind::Dealloc,
            0,
            u64::try_from(layout.size()).unwrap_or(u64::MAX),
            u32::try_from(layout.align()).unwrap_or(u32::MAX),
        );
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `ptr`/`layout` are valid for the wrapped allocator, and
        // `new_size` is the caller's requested size.
        let new_ptr = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            self.maybe_record(
                AllocKind::Realloc,
                u64::try_from(layout.size()).unwrap_or(u64::MAX),
                u64::try_from(new_size).unwrap_or(u64::MAX),
                u32::try_from(layout.align()).unwrap_or(u32::MAX),
            );
        }
        new_ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` is forwarded unchanged from our caller.
        let ptr = unsafe { self.inner.alloc_zeroed(layout) };
        if !ptr.is_null() {
            self.maybe_record(
                AllocKind::Alloc,
                0,
                u64::try_from(layout.size()).unwrap_or(u64::MAX),
                u32::try_from(layout.align()).unwrap_or(u32::MAX),
            );
        }
        ptr
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use std::alloc::System;

    fn layout() -> Layout {
        Layout::new::<u64>()
    }

    #[test]
    fn samples_with_stride_and_forwards() {
        let ring = AllocRing::<16>::new();
        let alloc = SampledAlloc::new(System, &ring, 4).with_clock(|| 42);
        let layout = layout();
        for _ in 0..4 {
            // SAFETY: `System` returns a valid allocation for `layout`, which we
            // release with the same layout below.
            let ptr = unsafe { alloc.alloc(layout) };
            assert!(!ptr.is_null());
            // SAFETY: `ptr` was just allocated by `alloc` with `layout`.
            unsafe { alloc.dealloc(ptr, layout) };
        }
        let stats = alloc.stats();
        assert_eq!(stats.calls, 8);
        assert_eq!(stats.recorded, 2, "every 4th call is sampled");
        let mut events = 0;
        while let Some(event) = ring.pop() {
            assert_eq!(event.timestamp_ns, 42);
            assert_eq!(event.new_bytes, 8);
            events += 1;
        }
        assert_eq!(events, 2);
    }

    #[test]
    fn reentrancy_guard_skips_recording() {
        let ring = AllocRing::<8>::new();
        let alloc = SampledAlloc::new(System, &ring, 1);
        alloc.guard.store(true, Ordering::Release);
        let layout = layout();
        // SAFETY: `System` returns a valid allocation for `layout`.
        let ptr = unsafe { alloc.alloc(layout) };
        assert!(!ptr.is_null());
        // SAFETY: `ptr` came from `alloc` with `layout`.
        unsafe { alloc.dealloc(ptr, layout) };
        alloc.guard.store(false, Ordering::Release);
        assert!(ring.pop().is_none(), "guarded calls must not record");
        assert_eq!(alloc.stats().skipped_reentrant, 2);
    }

    #[test]
    fn full_ring_counts_drops() {
        let ring = AllocRing::<2>::new();
        let alloc = SampledAlloc::new(System, &ring, 1);
        let layout = layout();
        let mut ptrs = Vec::new();
        for _ in 0..4 {
            // SAFETY: `System` returns a valid allocation for `layout`.
            ptrs.push(unsafe { alloc.alloc(layout) });
        }
        for ptr in ptrs {
            // SAFETY: each `ptr` came from `alloc` with `layout`.
            unsafe { alloc.dealloc(ptr, layout) };
        }
        assert!(alloc.stats().dropped > 0);
    }
}
