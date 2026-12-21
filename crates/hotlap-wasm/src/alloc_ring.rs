//! Fixed-capacity, allocation-free multi-producer/single-consumer ring.
//!
//! The ring stores fixed-size allocator events as plain atomics, so it is
//! `Sync`, works in `no_std`, and never allocates while an allocation is being
//! recorded. Producers (any thread calling the allocator) reserve a slot with a
//! CAS on `tail`; the single consumer drains with [`AllocRing::pop`].

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Number of `u64` words stored per ring slot.
pub const RING_WORDS: usize = 6;

const KIND_ALLOC: u64 = 1;
const KIND_DEALLOC: u64 = 2;
const KIND_REALLOC: u64 = 3;

/// Kind of allocator event stored in an [`AllocRing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocKind {
    /// A fresh allocation.
    Alloc,
    /// A deallocation.
    Dealloc,
    /// A reallocation.
    Realloc,
}

/// One allocator event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocEvent {
    /// Event kind.
    pub kind: AllocKind,
    /// Interned label or site id.
    pub label_id: u32,
    /// Previous size in bytes (realloc only).
    pub old_bytes: u64,
    /// Requested size in bytes (allocation size for dealloc).
    pub new_bytes: u64,
    /// Requested alignment.
    pub align: u32,
    /// Monotonic timestamp in nanoseconds.
    pub timestamp_ns: u64,
}

impl AllocEvent {
    fn to_words(self) -> [u64; RING_WORDS] {
        let kind = match self.kind {
            AllocKind::Alloc => KIND_ALLOC,
            AllocKind::Dealloc => KIND_DEALLOC,
            AllocKind::Realloc => KIND_REALLOC,
        };
        [
            kind,
            u64::from(self.label_id),
            self.old_bytes,
            self.new_bytes,
            u64::from(self.align),
            self.timestamp_ns,
        ]
    }

    fn from_words(words: [u64; RING_WORDS]) -> Option<Self> {
        let kind = match words[0] {
            KIND_ALLOC => AllocKind::Alloc,
            KIND_DEALLOC => AllocKind::Dealloc,
            KIND_REALLOC => AllocKind::Realloc,
            _ => return None,
        };
        Some(Self {
            kind,
            label_id: u32::try_from(words[1]).unwrap_or(u32::MAX),
            old_bytes: words[2],
            new_bytes: words[3],
            align: u32::try_from(words[4]).unwrap_or(u32::MAX),
            timestamp_ns: words[5],
        })
    }
}

struct AllocSlot {
    seq: AtomicU64,
    words: [AtomicU64; RING_WORDS],
}

impl AllocSlot {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            words: [const { AtomicU64::new(0) }; RING_WORDS],
        }
    }
}

/// Bounded MPMC ring for allocator events.
///
/// `CAP` is the number of slots; a full ring drops events instead of growing.
pub struct AllocRing<const CAP: usize> {
    slots: [AllocSlot; CAP],
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl<const CAP: usize> AllocRing<CAP> {
    /// Creates an empty ring.
    ///
    /// # Panics
    ///
    /// Panics at compile time when `CAP` is zero.
    #[must_use]
    pub const fn new() -> Self {
        assert!(CAP > 0, "AllocRing capacity must be non-zero");
        let mut slots = [const { AllocSlot::new() }; CAP];
        let mut i = 0;
        while i < CAP {
            slots[i].seq = AtomicU64::new(i as u64);
            i += 1;
        }
        Self {
            slots,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// Attempts to enqueue `event`, returning false when the ring is full.
    pub fn push(&self, event: AllocEvent) -> bool {
        let mut pos = self.tail.load(Ordering::Relaxed);
        loop {
            let slot = &self.slots[pos % CAP];
            let seq = slot.seq.load(Ordering::Acquire);
            let expected = pos as u64;
            match seq.cmp(&expected) {
                core::cmp::Ordering::Equal => {
                    match self.tail.compare_exchange_weak(
                        pos,
                        pos.wrapping_add(1),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            let words = event.to_words();
                            for (word, value) in slot.words.iter().zip(words) {
                                word.store(value, Ordering::Relaxed);
                            }
                            slot.seq.store(expected.wrapping_add(1), Ordering::Release);
                            return true;
                        }
                        Err(actual) => pos = actual,
                    }
                }
                core::cmp::Ordering::Less => return false,
                core::cmp::Ordering::Greater => pos = self.tail.load(Ordering::Relaxed),
            }
        }
    }

    /// Dequeues the oldest event. Only one consumer may call this at a time.
    pub fn pop(&self) -> Option<AllocEvent> {
        let pos = self.head.load(Ordering::Relaxed);
        let slot = &self.slots[pos % CAP];
        if slot.seq.load(Ordering::Acquire) != pos as u64 + 1 {
            return None;
        }
        let mut words = [0_u64; RING_WORDS];
        for (word, value) in words.iter_mut().zip(slot.words.iter()) {
            *word = value.load(Ordering::Relaxed);
        }
        slot.seq
            .store((pos as u64).wrapping_add(CAP as u64), Ordering::Release);
        self.head.store(pos.wrapping_add(1), Ordering::Relaxed);
        AllocEvent::from_words(words)
    }

    /// Returns true when no events are queued.
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::Relaxed) == self.tail.load(Ordering::Relaxed)
    }
}

impl<const CAP: usize> Default for AllocRing<CAP> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: u64) -> AllocEvent {
        AllocEvent {
            kind: AllocKind::Alloc,
            label_id: 7,
            old_bytes: 0,
            new_bytes: 32,
            align: 8,
            timestamp_ns: ts,
        }
    }

    #[test]
    fn fifo_order_and_full_ring_drops() {
        let ring = AllocRing::<4>::new();
        for ts in 0..4 {
            assert!(ring.push(event(ts)));
        }
        assert!(!ring.push(event(99)), "full ring must drop");
        for ts in 0..4 {
            let popped = ring.pop().expect("queued event");
            assert_eq!(popped.timestamp_ns, ts);
        }
        assert!(ring.pop().is_none());
        assert!(ring.is_empty());
        assert!(ring.push(event(5)), "space is reusable after drain");
    }

    #[test]
    fn wraps_around_capacity() {
        let ring = AllocRing::<2>::new();
        for ts in 0..10 {
            assert!(ring.push(event(ts)));
            assert_eq!(ring.pop().expect("event").timestamp_ns, ts);
        }
    }
}
