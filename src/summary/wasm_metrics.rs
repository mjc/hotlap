//! Structured WebAssembly startup, wait, and memory metrics.
//!
//! WebAssembly profiles mix populations that are not interchangeable:
//! compile and instantiation work happens before steady-state execution,
//! WASI/hostcall waits block the guest, and host heap, guest linear memory,
//! and guest-internal allocator samples measure different address spaces.
//! Every population in this module carries its own unit and denominator so
//! callers cannot silently sum across them.

use serde::{Deserialize, Serialize};
use std::fmt::{self, Write as _};

/// The default WebAssembly linear-memory page size: 64 KiB.
pub const WASM_PAGE_SIZE_BYTES: u64 = 65_536;

/// The 4 GiB address-space reservation commonly used to guard 32-bit
/// WebAssembly linear memory.
pub const WASM_32_VIRTUAL_GUARD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// One nanosecond duration population with an explicit event denominator.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TimeMeasure {
    /// Total duration in nanoseconds.
    pub nanos: u64,
    /// Number of events that produced `nanos`.
    pub events: u64,
}

impl TimeMeasure {
    /// Creates a duration population from a nanosecond total and its events.
    #[must_use]
    pub const fn new(nanos: u64, events: u64) -> Self {
        Self { nanos, events }
    }

    /// Adds one event of `nanos` to the population.
    pub fn record(&mut self, nanos: u64) {
        self.nanos = self.nanos.saturating_add(nanos);
        self.events = self.events.saturating_add(1);
    }

    /// Adds another population of the same unit and denominator kind.
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            nanos: self.nanos.saturating_add(other.nanos),
            events: self.events.saturating_add(other.events),
        }
    }

    /// Mean duration per event, or `None` when the denominator is zero.
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // A displayed mean is approximate by design.
    pub fn mean_nanos(self) -> Option<f64> {
        (self.events > 0).then(|| self.nanos as f64 / self.events as f64)
    }

    /// Returns whether the population has neither duration nor events.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.nanos == 0 && self.events == 0
    }
}

/// The compiler that produced a WebAssembly module.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmCompileKind {
    /// Cranelift, as used by Wasmtime.
    Cranelift,
    /// Winch, the Wasmtime baseline compiler.
    Winch,
    /// Liftoff, the V8 baseline compiler.
    Liftoff,
    /// `TurboFan`, the V8 optimizing compiler.
    TurboFan,
    /// Ahead-of-time compilation restored from a serialized module.
    AotDeserialize,
    /// Any other compiler or an unclassified compiler frame.
    Other,
}

impl WasmCompileKind {
    /// Every compiler population, in a stable order.
    pub const ALL: [Self; 6] = [
        Self::Cranelift,
        Self::Winch,
        Self::Liftoff,
        Self::TurboFan,
        Self::AotDeserialize,
        Self::Other,
    ];

    /// Stable lowercase name used by text output and serialized labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cranelift => "cranelift",
            Self::Winch => "winch",
            Self::Liftoff => "liftoff",
            Self::TurboFan => "turbofan",
            Self::AotDeserialize => "aot_deserialize",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for WasmCompileKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Compilation time split by compiler. Each field is a separate population.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WasmCompilationBreakdown {
    /// Cranelift compile time.
    pub cranelift: TimeMeasure,
    /// Winch compile time.
    pub winch: TimeMeasure,
    /// Liftoff compile time.
    pub liftoff: TimeMeasure,
    /// `TurboFan` compile time.
    pub turbofan: TimeMeasure,
    /// Serialized-module deserialization time.
    pub aot_deserialize: TimeMeasure,
    /// Compile time from an unclassified compiler.
    pub other: TimeMeasure,
}

impl WasmCompilationBreakdown {
    /// Records one compile event for `kind`.
    pub fn record(&mut self, kind: WasmCompileKind, nanos: u64) {
        self.measure_mut(kind).record(nanos);
    }

    /// Returns the population for `kind`.
    #[must_use]
    pub const fn measure(&self, kind: WasmCompileKind) -> TimeMeasure {
        match kind {
            WasmCompileKind::Cranelift => self.cranelift,
            WasmCompileKind::Winch => self.winch,
            WasmCompileKind::Liftoff => self.liftoff,
            WasmCompileKind::TurboFan => self.turbofan,
            WasmCompileKind::AotDeserialize => self.aot_deserialize,
            WasmCompileKind::Other => self.other,
        }
    }

    /// Sums the compiler populations.
    ///
    /// The sum is meaningful only for compile time: each compiler is a
    /// disjoint source, unlike host heap and linear memory bytes.
    #[must_use]
    pub fn total(&self) -> TimeMeasure {
        WasmCompileKind::ALL
            .into_iter()
            .fold(TimeMeasure::default(), |total, kind| {
                total.plus(self.measure(kind))
            })
    }

    fn measure_mut(&mut self, kind: WasmCompileKind) -> &mut TimeMeasure {
        match kind {
            WasmCompileKind::Cranelift => &mut self.cranelift,
            WasmCompileKind::Winch => &mut self.winch,
            WasmCompileKind::Liftoff => &mut self.liftoff,
            WasmCompileKind::TurboFan => &mut self.turbofan,
            WasmCompileKind::AotDeserialize => &mut self.aot_deserialize,
            WasmCompileKind::Other => &mut self.other,
        }
    }
}

/// A startup or execution phase attributable to a WebAssembly frame.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmPhase {
    /// Module validation before compilation.
    Validation,
    /// JIT or AOT compilation by a specific compiler.
    Compilation(WasmCompileKind),
    /// Instance and memory instantiation.
    Instantiation,
    /// Steady-state guest execution.
    GuestExecution,
    /// JS/WASM boundary transitions and hostcall entry overhead.
    Boundary,
}

/// Phase durations for one WebAssembly workload.
///
/// Startup phases and steady-state execution are separate populations: the
/// startup total never includes guest execution.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WasmPhaseBreakdown {
    /// Validation time.
    pub validation: TimeMeasure,
    /// Compilation time by compiler.
    pub compilation: WasmCompilationBreakdown,
    /// Instantiation time.
    pub instantiation: TimeMeasure,
    /// Steady-state guest execution.
    pub guest_execution: TimeMeasure,
    /// JS/WASM boundary overhead.
    pub boundary: TimeMeasure,
}

impl WasmPhaseBreakdown {
    /// Records one event for `phase`.
    pub fn record(&mut self, phase: WasmPhase, nanos: u64) {
        match phase {
            WasmPhase::Validation => self.validation.record(nanos),
            WasmPhase::Compilation(kind) => self.compilation.record(kind, nanos),
            WasmPhase::Instantiation => self.instantiation.record(nanos),
            WasmPhase::GuestExecution => self.guest_execution.record(nanos),
            WasmPhase::Boundary => self.boundary.record(nanos),
        }
    }

    /// Validation, compilation, and instantiation: the cold-start cost.
    #[must_use]
    pub fn startup(&self) -> TimeMeasure {
        self.validation
            .plus(self.compilation.total())
            .plus(self.instantiation)
    }

    /// Every phase, including steady-state execution and boundary overhead.
    #[must_use]
    pub fn total(&self) -> TimeMeasure {
        self.startup()
            .plus(self.guest_execution)
            .plus(self.boundary)
    }
}

/// A blocking wait observed in a WASI or hostcall frame.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmWaitKind {
    /// Readiness polling, including `wasi:io/poll` and `poll_oneoff`.
    Poll,
    /// Filesystem reads, writes, opens, and metadata calls.
    Filesystem,
    /// Socket accept, connect, send, and receive calls.
    Sockets,
    /// HTTP request and response work.
    Http,
    /// Clock reads, sleeps, and timers.
    ClockSleep,
    /// Locks, futexes, and other blocking hostcall waits.
    LockOther,
}

impl WasmWaitKind {
    /// Every wait population, in a stable order.
    pub const ALL: [Self; 6] = [
        Self::Poll,
        Self::Filesystem,
        Self::Sockets,
        Self::Http,
        Self::ClockSleep,
        Self::LockOther,
    ];

    /// Stable lowercase name used by text output and serialized labels.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Filesystem => "filesystem",
            Self::Sockets => "sockets",
            Self::Http => "http",
            Self::ClockSleep => "clock_sleep",
            Self::LockOther => "lock_other",
        }
    }
}

impl fmt::Display for WasmWaitKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One wait population that keeps cumulative time and wall-clock union apart.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WaitMeasure {
    /// Sum of wait durations. Overlapping waits are counted once per event.
    pub cumulative_nanos: u64,
    /// Wall-clock union of the wait intervals, when one was measured.
    pub wall_union_nanos: Option<u64>,
    /// Number of wait events.
    pub events: u64,
}

impl WaitMeasure {
    /// Creates a wait population from a cumulative total, an optional wall
    /// union, and the event denominator.
    #[must_use]
    pub const fn new(cumulative_nanos: u64, wall_union_nanos: Option<u64>, events: u64) -> Self {
        Self {
            cumulative_nanos,
            wall_union_nanos,
            events,
        }
    }

    /// Records one wait event.
    pub fn record(&mut self, cumulative_nanos: u64) {
        self.cumulative_nanos = self.cumulative_nanos.saturating_add(cumulative_nanos);
        self.events = self.events.saturating_add(1);
    }

    /// Mean cumulative wait per event, or `None` when there are no events.
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // A displayed mean is approximate by design.
    pub fn mean_cumulative_nanos(self) -> Option<f64> {
        (self.events > 0).then(|| self.cumulative_nanos as f64 / self.events as f64)
    }

    /// Returns whether a wall-clock union was measured for this population.
    #[must_use]
    pub const fn has_wall_union(self) -> bool {
        self.wall_union_nanos.is_some()
    }
}

/// Wait time by hostcall source, with guest CPU execution kept separate.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WasmWaitBreakdown {
    /// Readiness polling.
    pub poll: WaitMeasure,
    /// Filesystem waits.
    pub filesystem: WaitMeasure,
    /// Socket waits.
    pub sockets: WaitMeasure,
    /// HTTP waits.
    pub http: WaitMeasure,
    /// Clock reads, sleeps, and timers.
    pub clock_sleep: WaitMeasure,
    /// Locks, futexes, and other blocking waits.
    pub lock_other: WaitMeasure,
    /// Guest CPU execution samples: a duration population, never a wait.
    pub guest_cpu: TimeMeasure,
}

impl WasmWaitBreakdown {
    /// Records one wait event for `kind`.
    pub fn record(&mut self, kind: WasmWaitKind, cumulative_nanos: u64) {
        self.measure_mut(kind).record(cumulative_nanos);
    }

    /// Records one wait event and, when available, its wall-clock union.
    pub fn record_event(
        &mut self,
        kind: WasmWaitKind,
        cumulative_nanos: u64,
        wall_union_nanos: Option<u64>,
    ) {
        self.record(kind, cumulative_nanos);
        if let Some(wall_union) = wall_union_nanos {
            self.record_wall_union(kind, wall_union);
        }
    }

    /// Stores a measured wall-clock union for `kind`.
    ///
    /// A union is not a sum: callers must pass the measured union of the
    /// intervals, not the cumulative total.
    pub fn record_wall_union(&mut self, kind: WasmWaitKind, wall_union_nanos: u64) {
        self.measure_mut(kind).wall_union_nanos = Some(wall_union_nanos);
    }

    /// Returns the wait population for `kind`.
    #[must_use]
    pub const fn measure(&self, kind: WasmWaitKind) -> WaitMeasure {
        match kind {
            WasmWaitKind::Poll => self.poll,
            WasmWaitKind::Filesystem => self.filesystem,
            WasmWaitKind::Sockets => self.sockets,
            WasmWaitKind::Http => self.http,
            WasmWaitKind::ClockSleep => self.clock_sleep,
            WasmWaitKind::LockOther => self.lock_other,
        }
    }

    /// Sum of cumulative wait time across buckets.
    ///
    /// Overlapping waits can be counted more than once, so this is not wall
    /// time. Use [`Self::total_wall_union_nanos`] when a union was measured.
    #[must_use]
    pub fn total_cumulative_wait_nanos(&self) -> u64 {
        WasmWaitKind::ALL.into_iter().fold(0, |total, kind| {
            total.saturating_add(self.measure(kind).cumulative_nanos)
        })
    }

    /// Sum of the per-bucket wall-clock unions.
    ///
    /// Returns `None` unless every bucket with events also has a measured
    /// union. The sum assumes the buckets are disjoint in time.
    #[must_use]
    pub fn total_wall_union_nanos(&self) -> Option<u64> {
        let mut total = 0_u64;
        for kind in WasmWaitKind::ALL {
            let measure = self.measure(kind);
            if measure.events == 0 && measure.wall_union_nanos.is_none() {
                continue;
            }
            total = total.checked_add(measure.wall_union_nanos?)?;
        }
        Some(total)
    }

    /// Buckets that have events but no measured wall-clock union.
    #[must_use]
    pub fn unverified_wall_union_buckets(&self) -> Vec<WasmWaitKind> {
        WasmWaitKind::ALL
            .into_iter()
            .filter(|&kind| {
                let measure = self.measure(kind);
                measure.events > 0 && measure.wall_union_nanos.is_none()
            })
            .collect()
    }

    fn measure_mut(&mut self, kind: WasmWaitKind) -> &mut WaitMeasure {
        match kind {
            WasmWaitKind::Poll => &mut self.poll,
            WasmWaitKind::Filesystem => &mut self.filesystem,
            WasmWaitKind::Sockets => &mut self.sockets,
            WasmWaitKind::Http => &mut self.http,
            WasmWaitKind::ClockSleep => &mut self.clock_sleep,
            WasmWaitKind::LockOther => &mut self.lock_other,
        }
    }
}

/// Host runtime heap in bytes, with the sample denominator.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeapMeasure {
    /// Live host heap bytes at the measurement point.
    pub live_bytes: u64,
    /// Peak host heap bytes observed.
    pub peak_bytes: u64,
    /// Number of allocation samples behind the numbers.
    pub samples: u64,
}

impl HeapMeasure {
    /// Creates a host heap population.
    #[must_use]
    pub const fn new(live_bytes: u64, peak_bytes: u64, samples: u64) -> Self {
        Self {
            live_bytes,
            peak_bytes,
            samples,
        }
    }

    /// Records one host allocation sample.
    pub fn record_sample(&mut self, live_bytes: u64) {
        self.live_bytes = live_bytes;
        self.peak_bytes = self.peak_bytes.max(live_bytes);
        self.samples = self.samples.saturating_add(1);
    }

    /// Mean host heap bytes per sample, or `None` without samples.
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // A displayed mean is approximate by design.
    pub fn mean_sample_bytes(self) -> Option<f64> {
        (self.samples > 0).then(|| self.live_bytes as f64 / self.samples as f64)
    }
}

/// Guest-internal allocator sampling, distinct from the host runtime heap.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct AllocationSampleMeasure {
    /// Bytes attributed by summing the sampled allocation sizes.
    pub sampled_bytes: u64,
    /// Number of allocator samples.
    pub samples: u64,
    /// The allocator's sampling interval in bytes, when known.
    pub sampling_interval_bytes: Option<u64>,
}

impl AllocationSampleMeasure {
    /// Creates a guest allocator sample population.
    #[must_use]
    pub const fn new(
        sampled_bytes: u64,
        samples: u64,
        sampling_interval_bytes: Option<u64>,
    ) -> Self {
        Self {
            sampled_bytes,
            samples,
            sampling_interval_bytes,
        }
    }

    /// Records one allocator sample.
    pub fn record_sample(&mut self, sampled_bytes: u64) {
        self.sampled_bytes = self.sampled_bytes.saturating_add(sampled_bytes);
        self.samples = self.samples.saturating_add(1);
    }

    /// Estimated live bytes.
    ///
    /// With a sampling interval, each sample represents one interval, so the
    /// estimate is `samples * interval`. Without one, the raw sampled total is
    /// returned. Both are estimates and never host heap bytes.
    #[must_use]
    pub const fn estimated_live_bytes(&self) -> Option<u64> {
        if self.samples == 0 {
            return None;
        }
        Some(match self.sampling_interval_bytes {
            Some(interval) => self.samples.saturating_mul(interval),
            None => self.sampled_bytes,
        })
    }
}

/// Guest linear memory, including the reserved virtual guard mapping.
///
/// `virtual_guard_bytes` is reserved address space, not committed or live
/// memory. Live bytes are always derived from `committed_pages * page_size`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LinearMemoryMeasure {
    /// Reserved virtual address space, commonly a 4 GiB+ guard mapping.
    pub virtual_guard_bytes: u64,
    /// Committed WebAssembly pages.
    pub committed_pages: u64,
    /// Peak committed WebAssembly pages.
    pub peak_pages: u64,
    /// Bytes per WebAssembly page; defaults to 64 KiB.
    #[serde(default = "default_page_size")]
    pub page_size_bytes: u64,
    /// Number of `memory.grow` events.
    pub grow_events: u64,
    /// Elements in the instance's tables, not bytes.
    pub table_elements: u64,
    /// Number of instantiated memories or instances.
    pub instance_count: u64,
}

const fn default_page_size() -> u64 {
    WASM_PAGE_SIZE_BYTES
}

impl Default for LinearMemoryMeasure {
    fn default() -> Self {
        Self::new()
    }
}

impl LinearMemoryMeasure {
    /// Creates an empty linear-memory population with the default page size.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            virtual_guard_bytes: 0,
            committed_pages: 0,
            peak_pages: 0,
            page_size_bytes: WASM_PAGE_SIZE_BYTES,
            grow_events: 0,
            table_elements: 0,
            instance_count: 0,
        }
    }

    /// Creates an empty linear-memory population with an explicit page size.
    #[must_use]
    pub const fn with_page_size(page_size_bytes: u64) -> Self {
        Self {
            page_size_bytes,
            ..Self::new()
        }
    }

    /// Committed (live) linear-memory bytes. Never includes the virtual guard.
    #[must_use]
    pub const fn committed_bytes(&self) -> u64 {
        self.committed_pages.saturating_mul(self.page_size_bytes)
    }

    /// Peak committed linear-memory bytes. Never includes the virtual guard.
    #[must_use]
    pub const fn peak_bytes(&self) -> u64 {
        self.peak_pages.saturating_mul(self.page_size_bytes)
    }

    /// Live linear-memory bytes. This is an alias for committed bytes and is
    /// intentionally not derived from the virtual guard.
    #[must_use]
    pub const fn live_bytes(&self) -> u64 {
        self.committed_bytes()
    }

    /// Returns whether the reserved mapping is at least 4 GiB.
    #[must_use]
    pub const fn virtual_guard_is_4gib_or_more(&self) -> bool {
        self.virtual_guard_bytes >= WASM_32_VIRTUAL_GUARD_BYTES
    }

    /// Returns whether the virtual guard exceeds live committed memory.
    #[must_use]
    pub const fn guard_is_separate_from_live(&self) -> bool {
        self.virtual_guard_bytes > self.committed_bytes()
    }
}

/// Host heap, guest linear memory, and guest allocator sampling.
///
/// The three fields measure different address spaces and are never summed.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WasmMemoryBreakdown {
    /// Host runtime heap.
    pub host_heap: HeapMeasure,
    /// Guest linear memory, including its reserved virtual guard.
    pub linear_memory: LinearMemoryMeasure,
    /// Guest-internal allocator sampling, when available.
    pub guest_allocator: Option<AllocationSampleMeasure>,
}

impl WasmMemoryBreakdown {
    /// Returns whether guest allocator samples are present.
    #[must_use]
    pub fn has_guest_allocator_samples(&self) -> bool {
        self.guest_allocator
            .is_some_and(|allocator| allocator.samples > 0)
    }

    /// Returns whether the linear-memory reservation is a 4 GiB+ guard that
    /// must not be reported as live heap.
    #[must_use]
    pub const fn virtual_guard_is_not_live_heap(&self) -> bool {
        self.linear_memory.virtual_guard_is_4gib_or_more()
            && self.linear_memory.guard_is_separate_from_live()
    }
}

/// A notice that a WebAssembly summary may be misleading.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WasmWarning {
    /// No guest allocator samples were supplied.
    MissingGuestAllocatorSamples,
    /// A 4 GiB+ guard mapping exists and is not live heap.
    VirtualGuardNotLiveHeap {
        /// Reserved guard bytes.
        virtual_guard_bytes: u64,
        /// Committed live bytes.
        committed_bytes: u64,
    },
    /// Some wait buckets have cumulative time but no wall-clock union.
    UnverifiedWallUnion {
        /// Buckets missing a measured union.
        buckets: Vec<WasmWaitKind>,
    },
    /// Guest execution was sampled but boundary overhead was not.
    BoundaryOverheadUnmeasured,
}

impl fmt::Display for WasmWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingGuestAllocatorSamples => formatter.write_str(
                "guest allocator samples are missing; guest-internal heap usage is unknown",
            ),
            Self::VirtualGuardNotLiveHeap {
                virtual_guard_bytes,
                committed_bytes,
            } => write!(
                formatter,
                "virtual guard mapping of {virtual_guard_bytes} B is reserved address space, not live heap ({committed_bytes} B committed)"
            ),
            Self::UnverifiedWallUnion { buckets } => write!(
                formatter,
                "wall-clock union of wait time is unverified for buckets {buckets:?}"
            ),
            Self::BoundaryOverheadUnmeasured => formatter
                .write_str("guest execution was sampled but JS/WASM boundary overhead was not"),
        }
    }
}

/// A caveat that applies even when every metric is valid.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WasmDisclosure {
    /// Cumulative wait time may double count overlapping waits.
    CumulativeWaitIsNotWallTime,
    /// The virtual guard is a reservation, not committed memory.
    VirtualGuardIsReservedAddressSpace,
    /// Guest allocator numbers are sampled estimates.
    GuestAllocatorIsSampledEstimate,
    /// Guest CPU samples are not wait time.
    GuestCpuIsSeparateFromWaits,
    /// A summed wall union assumes the wait buckets are disjoint.
    WallUnionAssumesDisjointBuckets,
}

impl fmt::Display for WasmDisclosure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CumulativeWaitIsNotWallTime => {
                "cumulative wait time may double count overlapping waits; it is not wall time"
            }
            Self::VirtualGuardIsReservedAddressSpace => {
                "virtual guard bytes are reserved address space; only committed pages are live memory"
            }
            Self::GuestAllocatorIsSampledEstimate => {
                "guest allocator bytes are sampled estimates, not host heap"
            }
            Self::GuestCpuIsSeparateFromWaits => {
                "guest CPU samples are execution time and are kept out of wait totals"
            }
            Self::WallUnionAssumesDisjointBuckets => {
                "a summed wall union assumes the wait buckets do not overlap in time"
            }
        })
    }
}

/// An invalid unit, denominator, or memory invariant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WasmMetricError {
    /// The linear-memory page size is zero.
    ZeroPageSize,
    /// The linear-memory page size is not a power of two.
    PageSizeNotPowerOfTwo {
        /// The offending page size.
        page_size_bytes: u64,
    },
    /// Committed pages exceed peak pages.
    CommittedExceedsPeak {
        /// Committed pages.
        committed_pages: u64,
        /// Peak pages.
        peak_pages: u64,
    },
    /// Peak committed bytes exceed the reserved virtual guard.
    PeakExceedsVirtualGuard {
        /// Peak committed bytes.
        peak_bytes: u64,
        /// Reserved guard bytes.
        virtual_guard_bytes: u64,
    },
    /// The reserved guard is smaller than committed memory.
    VirtualGuardBelowCommitted {
        /// Reserved guard bytes.
        virtual_guard_bytes: u64,
        /// Committed bytes.
        committed_bytes: u64,
    },
    /// Host heap peak is below the live measurement.
    HostHeapPeakBelowLive {
        /// Live bytes.
        live_bytes: u64,
        /// Peak bytes.
        peak_bytes: u64,
    },
    /// Guest allocator bytes were reported without samples.
    SamplingWithoutSamples {
        /// Sampled bytes.
        sampled_bytes: u64,
    },
    /// The guest allocator sampling interval is zero bytes.
    ZeroSamplingInterval,
    /// A duration population has nanoseconds but no event denominator.
    MissingEventDenominator {
        /// Population name.
        population: String,
        /// Reported nanoseconds.
        nanos: u64,
    },
    /// A wait bucket has a wall union but no events.
    WallUnionWithoutEvents {
        /// Wait bucket.
        bucket: WasmWaitKind,
        /// Reported wall union.
        wall_union_nanos: u64,
    },
    /// A wait bucket's wall union exceeds its cumulative time.
    WallUnionExceedsCumulative {
        /// Wait bucket.
        bucket: WasmWaitKind,
        /// Reported wall union.
        wall_union_nanos: u64,
        /// Reported cumulative time.
        cumulative_nanos: u64,
    },
}

impl fmt::Display for WasmMetricError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroPageSize => formatter.write_str("wasm linear memory page size is zero"),
            Self::PageSizeNotPowerOfTwo { page_size_bytes } => write!(
                formatter,
                "wasm linear memory page size {page_size_bytes} B is not a power of two"
            ),
            Self::CommittedExceedsPeak {
                committed_pages,
                peak_pages,
            } => write!(
                formatter,
                "committed pages {committed_pages} exceed peak pages {peak_pages}"
            ),
            Self::PeakExceedsVirtualGuard {
                peak_bytes,
                virtual_guard_bytes,
            } => write!(
                formatter,
                "peak linear memory {peak_bytes} B exceeds virtual guard reservation {virtual_guard_bytes} B"
            ),
            Self::VirtualGuardBelowCommitted {
                virtual_guard_bytes,
                committed_bytes,
            } => write!(
                formatter,
                "virtual guard reservation {virtual_guard_bytes} B is smaller than committed memory {committed_bytes} B"
            ),
            Self::HostHeapPeakBelowLive {
                live_bytes,
                peak_bytes,
            } => write!(
                formatter,
                "host heap peak {peak_bytes} B is below live {live_bytes} B"
            ),
            Self::SamplingWithoutSamples { sampled_bytes } => write!(
                formatter,
                "guest allocator sampled {sampled_bytes} B with no samples"
            ),
            Self::ZeroSamplingInterval => {
                formatter.write_str("guest allocator sampling interval is zero bytes")
            }
            Self::MissingEventDenominator { population, nanos } => write!(
                formatter,
                "{population} reports {nanos} ns with no event denominator"
            ),
            Self::WallUnionWithoutEvents {
                bucket,
                wall_union_nanos,
            } => write!(
                formatter,
                "wait bucket {bucket} reports a wall union of {wall_union_nanos} ns with no events"
            ),
            Self::WallUnionExceedsCumulative {
                bucket,
                wall_union_nanos,
                cumulative_nanos,
            } => write!(
                formatter,
                "wait bucket {bucket} wall union {wall_union_nanos} ns exceeds cumulative {cumulative_nanos} ns"
            ),
        }
    }
}

impl std::error::Error for WasmMetricError {}

/// The combined WebAssembly resource summary.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WasmResourceSummary {
    /// Compile, instantiation, execution, and boundary phases.
    pub phases: WasmPhaseBreakdown,
    /// Host heap, linear memory, and guest allocator sampling.
    pub memory: WasmMemoryBreakdown,
    /// WASI/hostcall waits and guest CPU samples.
    pub waits: WasmWaitBreakdown,
    /// Notices that the numbers may be misleading.
    pub warnings: Vec<WasmWarning>,
    /// Caveats that apply even when every metric is valid.
    pub disclosures: Vec<WasmDisclosure>,
}

impl WasmResourceSummary {
    /// Builds a summary and derives its warnings and disclosures.
    #[must_use]
    pub fn from_parts(
        phases: WasmPhaseBreakdown,
        memory: WasmMemoryBreakdown,
        waits: WasmWaitBreakdown,
    ) -> Self {
        let mut summary = Self {
            phases,
            memory,
            waits,
            warnings: Vec::new(),
            disclosures: Vec::new(),
        };
        summary.refresh_notices();
        summary
    }

    /// Recomputes `warnings` and `disclosures` from the current metrics.
    pub fn refresh_notices(&mut self) {
        self.warnings = self.derived_warnings();
        self.disclosures = self.derived_disclosures();
    }

    /// Warnings implied by the current metrics, in a stable order.
    #[must_use]
    pub fn derived_warnings(&self) -> Vec<WasmWarning> {
        let mut warnings = Vec::new();
        if !self.memory.has_guest_allocator_samples() {
            warnings.push(WasmWarning::MissingGuestAllocatorSamples);
        }
        let linear = self.memory.linear_memory;
        if linear.virtual_guard_is_4gib_or_more() {
            warnings.push(WasmWarning::VirtualGuardNotLiveHeap {
                virtual_guard_bytes: linear.virtual_guard_bytes,
                committed_bytes: linear.committed_bytes(),
            });
        }
        let unverified = self.waits.unverified_wall_union_buckets();
        if !unverified.is_empty() {
            warnings.push(WasmWarning::UnverifiedWallUnion {
                buckets: unverified,
            });
        }
        if self.phases.boundary.events == 0 && self.phases.guest_execution.events > 0 {
            warnings.push(WasmWarning::BoundaryOverheadUnmeasured);
        }
        warnings
    }

    /// Disclosures implied by the current metrics, in a stable order.
    #[must_use]
    pub fn derived_disclosures(&self) -> Vec<WasmDisclosure> {
        let mut disclosures = Vec::new();
        if self.waits.total_cumulative_wait_nanos() > 0 {
            disclosures.push(WasmDisclosure::CumulativeWaitIsNotWallTime);
        }
        if self.memory.linear_memory.virtual_guard_bytes > 0 {
            disclosures.push(WasmDisclosure::VirtualGuardIsReservedAddressSpace);
        }
        if self.memory.has_guest_allocator_samples() {
            disclosures.push(WasmDisclosure::GuestAllocatorIsSampledEstimate);
        }
        if self.waits.guest_cpu.events > 0 {
            disclosures.push(WasmDisclosure::GuestCpuIsSeparateFromWaits);
        }
        if self.waits.total_wall_union_nanos().is_some()
            && WasmWaitKind::ALL
                .into_iter()
                .filter(|&kind| self.waits.measure(kind).events > 0)
                .count()
                > 1
        {
            disclosures.push(WasmDisclosure::WallUnionAssumesDisjointBuckets);
        }
        disclosures
    }

    /// Checks page, denominator, and memory invariants across every population.
    ///
    /// # Errors
    /// Returns every violated invariant instead of silently repairing the data.
    pub fn validate(&self) -> Result<(), Vec<WasmMetricError>> {
        let mut errors = Vec::new();
        self.phases.validate_into(&mut errors);
        self.memory.validate_into(&mut errors);
        self.waits.validate_into(&mut errors);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Renders a human-readable summary.
    ///
    /// Guard reservations, committed memory, cumulative waits, and wall unions
    /// are printed separately so they can never be read as one total.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = String::new();
        self.write_phases(&mut text);
        self.write_memory(&mut text);
        self.write_waits(&mut text);
        text.push_str("warnings\n");
        for warning in &self.warnings {
            let _ = writeln!(text, "  - {warning}");
        }
        text.push_str("disclosures\n");
        for disclosure in &self.disclosures {
            let _ = writeln!(text, "  - {disclosure}");
        }
        text
    }

    fn write_phases(&self, text: &mut String) {
        text.push_str("wasm phases (durations in ns; denominator is events)\n");
        write_time_measure(text, "validation", self.phases.validation);
        for kind in WasmCompileKind::ALL {
            write_time_measure(
                text,
                &format!("compilation/{kind}"),
                self.phases.compilation.measure(kind),
            );
        }
        write_time_measure(text, "instantiation", self.phases.instantiation);
        write_time_measure(text, "startup total", self.phases.startup());
        write_time_measure(
            text,
            "steady-state guest execution",
            self.phases.guest_execution,
        );
        write_time_measure(text, "JS/WASM boundary", self.phases.boundary);
    }

    fn write_memory(&self, text: &mut String) {
        let heap = self.memory.host_heap;
        let _ = writeln!(
            text,
            "wasm memory\n  host runtime heap: live {} B, peak {} B over {} samples",
            heap.live_bytes, heap.peak_bytes, heap.samples
        );
        let linear = self.memory.linear_memory;
        let _ = writeln!(
            text,
            "  guest linear memory: committed {} B ({} pages x {} B/page), peak {} B, virtual guard {} B reserved, {} grow events, {} table elements, {} instances",
            linear.committed_bytes(),
            linear.committed_pages,
            linear.page_size_bytes,
            linear.peak_bytes(),
            linear.virtual_guard_bytes,
            linear.grow_events,
            linear.table_elements,
            linear.instance_count
        );
        match self.memory.guest_allocator {
            Some(allocator) => {
                let _ = writeln!(
                    text,
                    "  guest allocator: sampled {} B over {} samples, sampling interval {}, estimate {:?} B",
                    allocator.sampled_bytes,
                    allocator.samples,
                    allocator
                        .sampling_interval_bytes
                        .map_or_else(|| "unknown".to_owned(), |interval| format!("{interval} B")),
                    allocator.estimated_live_bytes()
                );
            }
            None => text.push_str("  guest allocator: unavailable\n"),
        }
    }

    fn write_waits(&self, text: &mut String) {
        text.push_str("wasm waits (cumulative ns may overlap; wall union ns is separate)\n");
        for kind in WasmWaitKind::ALL {
            write_wait_measure(text, kind.as_str(), self.waits.measure(kind));
        }
        write_time_measure(text, "guest CPU", self.waits.guest_cpu);
    }
}

impl WasmPhaseBreakdown {
    fn validate_into(&self, errors: &mut Vec<WasmMetricError>) {
        validate_time_population("validation", self.validation, errors);
        for kind in WasmCompileKind::ALL {
            validate_time_population(kind.as_str(), self.compilation.measure(kind), errors);
        }
        validate_time_population("instantiation", self.instantiation, errors);
        validate_time_population("guest_execution", self.guest_execution, errors);
        validate_time_population("boundary", self.boundary, errors);
    }
}

impl WasmMemoryBreakdown {
    fn validate_into(&self, errors: &mut Vec<WasmMetricError>) {
        let linear = self.linear_memory;
        if linear.page_size_bytes == 0 {
            errors.push(WasmMetricError::ZeroPageSize);
        } else if !linear.page_size_bytes.is_power_of_two() {
            errors.push(WasmMetricError::PageSizeNotPowerOfTwo {
                page_size_bytes: linear.page_size_bytes,
            });
        }
        if linear.committed_pages > linear.peak_pages {
            errors.push(WasmMetricError::CommittedExceedsPeak {
                committed_pages: linear.committed_pages,
                peak_pages: linear.peak_pages,
            });
        }
        if linear.virtual_guard_bytes > 0 {
            if linear.peak_bytes() > linear.virtual_guard_bytes {
                errors.push(WasmMetricError::PeakExceedsVirtualGuard {
                    peak_bytes: linear.peak_bytes(),
                    virtual_guard_bytes: linear.virtual_guard_bytes,
                });
            }
            if linear.virtual_guard_bytes < linear.committed_bytes() {
                errors.push(WasmMetricError::VirtualGuardBelowCommitted {
                    virtual_guard_bytes: linear.virtual_guard_bytes,
                    committed_bytes: linear.committed_bytes(),
                });
            }
        }
        if self.host_heap.peak_bytes < self.host_heap.live_bytes {
            errors.push(WasmMetricError::HostHeapPeakBelowLive {
                live_bytes: self.host_heap.live_bytes,
                peak_bytes: self.host_heap.peak_bytes,
            });
        }
        if let Some(allocator) = self.guest_allocator {
            if allocator.samples == 0 && allocator.sampled_bytes > 0 {
                errors.push(WasmMetricError::SamplingWithoutSamples {
                    sampled_bytes: allocator.sampled_bytes,
                });
            }
            if allocator.sampling_interval_bytes == Some(0) {
                errors.push(WasmMetricError::ZeroSamplingInterval);
            }
        }
    }
}

impl WasmWaitBreakdown {
    fn validate_into(&self, errors: &mut Vec<WasmMetricError>) {
        for kind in WasmWaitKind::ALL {
            let measure = self.measure(kind);
            if measure.cumulative_nanos > 0 && measure.events == 0 {
                errors.push(WasmMetricError::MissingEventDenominator {
                    population: format!("wait:{}", kind.as_str()),
                    nanos: measure.cumulative_nanos,
                });
            }
            if let Some(wall_union) = measure.wall_union_nanos {
                if measure.events == 0 {
                    errors.push(WasmMetricError::WallUnionWithoutEvents {
                        bucket: kind,
                        wall_union_nanos: wall_union,
                    });
                }
                if wall_union > measure.cumulative_nanos {
                    errors.push(WasmMetricError::WallUnionExceedsCumulative {
                        bucket: kind,
                        wall_union_nanos: wall_union,
                        cumulative_nanos: measure.cumulative_nanos,
                    });
                }
            }
        }
        validate_time_population("wait_guest_cpu", self.guest_cpu, errors);
    }
}

fn validate_time_population(
    population: &str,
    measure: TimeMeasure,
    errors: &mut Vec<WasmMetricError>,
) {
    if measure.nanos > 0 && measure.events == 0 {
        errors.push(WasmMetricError::MissingEventDenominator {
            population: population.to_owned(),
            nanos: measure.nanos,
        });
    }
}

fn write_time_measure(text: &mut String, name: &str, measure: TimeMeasure) {
    if let Some(mean) = measure.mean_nanos() {
        let _ = writeln!(
            text,
            "  {name}: {} ns over {} events (mean {mean:.1} ns)",
            measure.nanos, measure.events
        );
    } else {
        let _ = writeln!(
            text,
            "  {name}: {} ns over {} events",
            measure.nanos, measure.events
        );
    }
}

fn write_wait_measure(text: &mut String, name: &str, measure: WaitMeasure) {
    let wall_union = match measure.wall_union_nanos {
        Some(union) => format!("{union} ns"),
        None => "unverified".to_owned(),
    };
    let _ = writeln!(
        text,
        "  {name}: cumulative {} ns, wall union {wall_union}, {} events",
        measure.cumulative_nanos, measure.events
    );
}

/// Classifies a compiler frame into a compile population.
///
/// Matching is case-insensitive. Named compilers are checked before generic
/// V8 compiler frames so Liftoff is not folded into `TurboFan`.
#[must_use]
pub fn classify_compiler_frame(frame: &str) -> Option<WasmCompileKind> {
    let frame = frame.to_ascii_lowercase();
    if frame.contains("liftoff") {
        return Some(WasmCompileKind::Liftoff);
    }
    if frame.contains("turbofan") {
        return Some(WasmCompileKind::TurboFan);
    }
    if frame.contains("cranelift") {
        return Some(WasmCompileKind::Cranelift);
    }
    if frame.contains("winch") {
        return Some(WasmCompileKind::Winch);
    }
    if frame.contains("aot_deserialize")
        || frame.contains("module_deserialize")
        || (frame.contains("deserialize") && frame.contains("module"))
    {
        return Some(WasmCompileKind::AotDeserialize);
    }
    if frame.contains("wasm_compile")
        || frame.contains("compile_module")
        || frame.contains("wasm::compiler")
        || frame.contains("wasm_compiler")
    {
        return Some(WasmCompileKind::Other);
    }
    None
}

/// Classifies a WASI or hostcall frame into a wait population.
///
/// Matching is case-insensitive and ordered from the most specific interface
/// name to broad fallbacks such as `sleep` and `lock`.
#[must_use]
pub fn classify_wasi_frame(frame: &str) -> Option<WasmWaitKind> {
    let frame = frame.to_ascii_lowercase();
    if frame.contains("wasi:io/poll")
        || frame.contains("poll_oneoff")
        || frame.contains("epoll_wait")
        || frame.contains("poll::poll")
    {
        return Some(WasmWaitKind::Poll);
    }
    if frame.contains("wasi:http")
        || frame.contains("http_request")
        || frame.contains("http_client")
        || frame.contains("hyper::")
    {
        return Some(WasmWaitKind::Http);
    }
    if frame.contains("wasi:sockets")
        || frame.contains("sock_")
        || frame.contains("tcp_")
        || frame.contains("udp_")
    {
        return Some(WasmWaitKind::Sockets);
    }
    if frame.contains("clock_time_get")
        || frame.contains("clock_res_get")
        || frame.contains("clock_nanosleep")
        || frame.contains("nanosleep")
        || frame.contains("sleep")
        || frame.contains("timer")
    {
        return Some(WasmWaitKind::ClockSleep);
    }
    if frame.contains("wasi:filesystem")
        || frame.contains("wasi_common")
        || frame.contains("fd_read")
        || frame.contains("fd_write")
        || frame.contains("fd_seek")
        || frame.contains("fd_close")
        || frame.contains("fd_filestat")
        || frame.contains("path_open")
        || frame.contains("path_readlink")
        || frame.contains("filestat")
    {
        return Some(WasmWaitKind::Filesystem);
    }
    if frame.contains("futex")
        || frame.contains("mutex")
        || frame.contains("parking_lot")
        || frame.contains("lock")
    {
        return Some(WasmWaitKind::LockOther);
    }
    None
}

/// What a hostcall frame represents.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HostcallKind {
    /// A blocking wait with a specific source.
    Wait(WasmWaitKind),
    /// A JS/WASM or guest/host transition with no observed wait.
    Boundary,
}

/// Classifies a hostcall frame as a wait or a boundary transition.
#[must_use]
pub fn classify_hostcall_frame(frame: &str) -> Option<HostcallKind> {
    if let Some(kind) = classify_wasi_frame(frame) {
        return Some(HostcallKind::Wait(kind));
    }
    let frame = frame.to_ascii_lowercase();
    if frame.contains("wasmtime_runtime::")
        || frame.contains("wasmer_vm")
        || frame.contains("wasm_to_host")
        || frame.contains("host_to_wasm")
        || frame.contains("wasm_to_js")
        || frame.contains("js_to_wasm")
        || frame.contains("hostcall")
        || frame.contains("traphandler")
    {
        return Some(HostcallKind::Boundary);
    }
    None
}

/// Classifies a frame into a startup, execution, or boundary phase.
///
/// Compiler classification runs first so a V8 compiler frame is not mistaken
/// for steady-state execution.
#[must_use]
pub fn classify_phase_frame(frame: &str) -> Option<WasmPhase> {
    if let Some(kind) = classify_compiler_frame(frame) {
        return Some(WasmPhase::Compilation(kind));
    }
    let frame = frame.to_ascii_lowercase();
    if frame.contains("wasm_to_js")
        || frame.contains("js_to_wasm")
        || frame.contains("wasm_to_host")
        || frame.contains("host_to_wasm")
        || frame.contains("boundary")
    {
        return Some(WasmPhase::Boundary);
    }
    if frame.contains("instantiate") || frame.contains("instance::new") {
        return Some(WasmPhase::Instantiation);
    }
    if frame.contains("validate")
        && (frame.contains("wasm") || frame.contains("module") || frame.contains("function"))
    {
        return Some(WasmPhase::Validation);
    }
    if frame.contains("wasm")
        && (frame.contains("interpreter")
            || frame.contains("execute")
            || frame.contains("::call")
            || frame.contains("run"))
    {
        return Some(WasmPhase::GuestExecution);
    }
    None
}
