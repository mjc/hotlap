//! ERTS memory category accounting, carrier utilization, candidate refcounted binary
//! holders (never summed as exclusive), and GC churn vs retention classification.

use serde::{Deserialize, Serialize};

/// ERTS memory categories from `erlang:memory/0`, kept separate from native heap bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErtsMemoryBreakdown {
    pub total_bytes: u64,
    pub processes_bytes: u64,
    pub system_bytes: u64,
    pub atom_bytes: u64,
    pub binary_bytes: u64,
    pub code_bytes: u64,
    pub ets_bytes: u64,
    pub separated_from_native_heap: bool,
}

impl ErtsMemoryBreakdown {
    /// Checks whether ERTS subcategory bytes fit within `system_bytes` and `total_bytes`
    /// without silent overflow.
    #[must_use]
    pub fn subcategories_fit_total(&self) -> bool {
        let Some(top_sum) = self.processes_bytes.checked_add(self.system_bytes) else {
            return false;
        };
        let Some(sys_sum) = self
            .atom_bytes
            .checked_add(self.binary_bytes)
            .and_then(|s| s.checked_add(self.code_bytes))
            .and_then(|s| s.checked_add(self.ets_bytes))
        else {
            return false;
        };
        top_sum <= self.total_bytes && sys_sum <= self.system_bytes
    }
}

/// Allocator carrier utilization snapshot (`allocated_bytes` vs `carriers_size_bytes`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CarrierUtilization {
    pub allocator: String,
    pub allocated_bytes: u64,
    pub carriers_size_bytes: u64,
    pub utilization: Option<f64>,
}

impl CarrierUtilization {
    #[must_use]
    pub fn new(
        allocator: impl Into<String>,
        allocated_bytes: u64,
        carriers_size_bytes: u64,
    ) -> Self {
        let utilization = if carriers_size_bytes == 0 || allocated_bytes > carriers_size_bytes {
            None
        } else {
            #[allow(clippy::cast_precision_loss)]
            let u = allocated_bytes as f64 / carriers_size_bytes as f64;
            Some(u)
        };
        Self {
            allocator: allocator.into(),
            allocated_bytes,
            carriers_size_bytes,
            utilization,
        }
    }
}

/// One candidate holder of shared refcounted binaries.
/// Shared binary bytes may overlap across processes and must never be summed as exclusive totals.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RefcBinaryCandidate {
    pub pid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_name: Option<String>,
    pub refc_count: u64,
    pub referenced_bytes: u64,
    pub shared_candidate: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RefcBinaryHolderReport {
    pub candidates: Vec<RefcBinaryCandidate>,
    pub note: &'static str,
    /// Always `None`: candidate referenced bytes overlap across processes and cannot be summed.
    pub exclusive_total_bytes: Option<u64>,
}

/// Ranks bounded refcounted binary holder candidates without double-counting shared bytes.
#[must_use]
pub fn rank_refc_binary_candidates(
    mut candidates: Vec<RefcBinaryCandidate>,
    limit: usize,
) -> RefcBinaryHolderReport {
    for c in &mut candidates {
        c.shared_candidate = true;
    }
    candidates.sort_by(|a, b| {
        b.referenced_bytes
            .cmp(&a.referenced_bytes)
            .then_with(|| b.refc_count.cmp(&a.refc_count))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    candidates.truncate(limit);
    RefcBinaryHolderReport {
        candidates,
        note: "Shared refcounted binaries may be referenced by multiple processes; candidate bytes are not summed.",
        exclusive_total_bytes: None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcBehavior {
    /// High GC collections/words reclaimed while live process memory stayed flat.
    GcChurn,
    /// Live process memory grew meaningfully across the observation window.
    RetentionGrowth,
    /// Minimal GC activity and flat live memory.
    Stable,
    /// Missing or inverted sample window; cannot classify.
    InsufficientData,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GcClassification {
    pub behavior: GcBehavior,
    pub gc_count_delta: Option<u64>,
    pub gc_words_delta: Option<u64>,
    pub live_bytes_delta: Option<i128>,
    pub note: &'static str,
}

/// Distinguishes GC churn from sustained heap retention across two monotonic observations.
#[must_use]
pub fn classify_gc_behavior(
    first_window_ns: i64,
    last_window_ns: i64,
    gc_count: (u64, u64),
    gc_words: (u64, u64),
    live_bytes: (u64, u64),
) -> GcClassification {
    if last_window_ns <= first_window_ns || gc_count.1 < gc_count.0 || gc_words.1 < gc_words.0 {
        return GcClassification {
            behavior: GcBehavior::InsufficientData,
            gc_count_delta: None,
            gc_words_delta: None,
            live_bytes_delta: None,
            note: "requires strictly increasing monotonic timestamps and non-negative GC deltas",
        };
    }
    let count_delta = gc_count.1 - gc_count.0;
    let words_delta = gc_words.1 - gc_words.0;
    let live_delta = i128::from(live_bytes.1) - i128::from(live_bytes.0);
    let growth_threshold = i128::from(live_bytes.0 / 10).max(1_048_576);
    let behavior = if live_delta >= growth_threshold {
        GcBehavior::RetentionGrowth
    } else if count_delta >= 10 || words_delta >= 1_000_000 {
        GcBehavior::GcChurn
    } else {
        GcBehavior::Stable
    };
    let note = match behavior {
        GcBehavior::GcChurn => "high GC reclamation with relatively flat live memory",
        GcBehavior::RetentionGrowth => "live memory grew above threshold across the window",
        GcBehavior::Stable => "low GC activity and stable live memory",
        GcBehavior::InsufficientData => "insufficient data",
    };
    GcClassification {
        behavior,
        gc_count_delta: Some(count_delta),
        gc_words_delta: Some(words_delta),
        live_bytes_delta: Some(live_delta),
        note,
    }
}
