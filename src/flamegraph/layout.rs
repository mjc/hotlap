//! Geometry and label layout helpers for flamegraph rendering.

use std::collections::BTreeMap;

use crate::flamegraph::style::{MAX_GAP_PX, MAX_RX_PX};

/// Minimal frame interval used for pre-pruning exact self-weight computation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FrameInterval {
    pub depth: usize,
    pub start_time: u64,
    pub end_time: u64,
}

/// Computes exact exclusive (self) weight for every frame before display pruning.
///
/// Each frame's self weight equals its own span (`end_time - start_time`) minus
/// the sum of spans of its direct children (frames at `depth + 1` contained within
/// `[start_time, end_time]`). Uses saturating arithmetic and runs in O(n log n) time.
#[must_use]
pub(crate) fn compute_self_weights(frames: &[FrameInterval]) -> Vec<u64> {
    let mut by_depth: BTreeMap<usize, Vec<(u64, u64, usize)>> = BTreeMap::new();
    for (idx, frame) in frames.iter().enumerate() {
        by_depth
            .entry(frame.depth)
            .or_default()
            .push((frame.start_time, frame.end_time, idx));
    }
    for children in by_depth.values_mut() {
        children.sort_unstable();
    }

    let mut self_weights = vec![0_u64; frames.len()];
    for (idx, frame) in frames.iter().enumerate() {
        let child_sum = frame
            .depth
            .checked_add(1)
            .and_then(|child_depth| by_depth.get(&child_depth))
            .map_or(0, |children| {
                sum_contained_children(children, frame.start_time, frame.end_time)
            });
        self_weights[idx] = frame
            .end_time
            .saturating_sub(frame.start_time)
            .saturating_sub(child_sum);
    }
    self_weights
}

/// Sums the spans of children contained in `[start_time, end_time]`, clamped to it.
#[must_use]
fn sum_contained_children(children: &[(u64, u64, usize)], start_time: u64, end_time: u64) -> u64 {
    let first = children.partition_point(|child| child.0 < start_time);
    let mut sum = 0_u64;
    for &(child_start, child_end, _) in &children[first..] {
        if child_start >= end_time {
            break;
        }
        let overlap = child_end
            .min(end_time)
            .saturating_sub(child_start.max(start_time));
        sum = sum.saturating_add(overlap);
    }
    sum
}

/// Computes inset `(x, width, rx)` in pixels for a frame rectangle.
///
/// Mirrors the Wave 1 comp proportions: up to 1.3px inter-frame gap (scaled down
/// for very narrow bars) and rounded corners up to 3.0px.
#[must_use]
pub(crate) fn rect_geometry(left_px: f64, width_px: f64) -> (f64, f64, f64) {
    let w = width_px.max(0.0);
    let gap = (w * 0.14).min(MAX_GAP_PX);
    let rx = (w * 0.15).min(MAX_RX_PX);
    let x = gap.mul_add(0.5, left_px);
    let inner_w = (w - gap).max(0.0);
    (x, inner_w, rx)
}

/// Estimates rendered horizontal advance width in pixels for a monospace label.
#[must_use]
pub(crate) fn approx_text_width(text: &str, font_size: f64, font_width: f64) -> f64 {
    if text.is_empty() || font_size <= 0.0 || font_width <= 0.0 {
        return 0.0;
    }
    let per_char = font_size * font_width;
    text.chars().fold(0.0, |width, _| width + per_char)
}

/// Truncates a frame label to fit within `avail_px` using a single ellipsis (`…`).
///
/// Returns `None` when the frame is too narrow for a readable label (under 21px
/// or fewer than two characters plus ellipsis). For labels starting with `"task "`,
/// preserves the numeric/ID suffix as `"…<id>"` when the full label does not fit.
#[must_use]
pub(crate) fn truncate_label(
    name: &str,
    avail_px: f64,
    font_size: f64,
    font_width: f64,
) -> Option<String> {
    if !avail_px.is_finite() || avail_px < 21.0 || name.is_empty() {
        return None;
    }
    if approx_text_width(name, font_size, font_width) <= avail_px {
        return Some(name.to_owned());
    }
    if let Some(suffix) = name
        .strip_prefix("task ")
        .filter(|suffix| !suffix.is_empty())
    {
        let short = format!("\u{2026}{suffix}");
        return (approx_text_width(&short, font_size, font_width) <= avail_px).then_some(short);
    }

    let mut chars: Vec<char> = name.chars().collect();
    while chars.len() > 2 {
        chars.pop();
        let mut candidate: String = chars.iter().copied().collect();
        candidate.push('\u{2026}');
        if approx_text_width(&candidate, font_size, font_width) <= avail_px {
            return Some(candidate);
        }
    }
    None
}

/// Returns true when a frame is wide enough to display a right-aligned inline
/// percentage without colliding with its truncated label.
#[must_use]
pub(crate) fn should_show_percent(
    rect_width_px: f64,
    label_text: &str,
    font_size: f64,
    font_width: f64,
) -> bool {
    let label_w = approx_text_width(label_text, font_size, font_width);
    rect_width_px > 150.0 && rect_width_px > label_w + 83.0
}

/// Formats the Wave 1 `aria-label` carrying exact inclusive and self weights.
#[must_use]
pub(crate) fn format_aria_label(
    display_name: &str,
    inclusive_txt: &str,
    inclusive_pct: f64,
    self_txt: &str,
    self_pct: f64,
    count_name: &str,
) -> String {
    format!(
        "{display_name}, inclusive {inclusive_txt} {count_name} {inclusive_pct:.2}%, self {self_txt} {count_name} {self_pct:.2}%"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FONT_SIZE: f64 = 12.0;
    const FONT_WIDTH: f64 = 0.6;
    const CHAR_PX: f64 = FONT_SIZE * FONT_WIDTH;

    fn frame(depth: usize, start_time: u64, end_time: u64) -> FrameInterval {
        FrameInterval {
            depth,
            start_time,
            end_time,
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn self_weights_leaf_is_its_span() {
        assert_eq!(compute_self_weights(&[frame(0, 0, 100)]), vec![100]);
    }

    #[test]
    fn self_weights_nested_chain_subtracts_direct_child() {
        let frames = [frame(0, 0, 100), frame(1, 0, 100), frame(2, 0, 40)];
        assert_eq!(compute_self_weights(&frames), vec![0, 60, 40]);
    }

    #[test]
    fn self_weights_siblings_are_summed() {
        let frames = [frame(0, 0, 100), frame(1, 10, 30), frame(1, 40, 70)];
        assert_eq!(compute_self_weights(&frames), vec![50, 20, 30]);
    }

    #[test]
    fn self_weights_handle_unsorted_input() {
        let frames = [frame(1, 0, 50), frame(0, 0, 100), frame(1, 50, 100)];
        assert_eq!(compute_self_weights(&frames), vec![50, 0, 50]);
    }

    #[test]
    fn self_weights_zero_width_frame_is_zero() {
        let frames = [frame(0, 5, 5), frame(1, 5, 5)];
        assert_eq!(compute_self_weights(&frames), vec![0, 0]);
    }

    #[test]
    fn self_weights_subtract_child_that_would_be_pruned() {
        let frames = [frame(0, 0, 100), frame(1, 20, 21)];
        assert_eq!(compute_self_weights(&frames), vec![99, 1]);
    }

    #[test]
    fn self_weights_clamp_child_extending_past_parent() {
        let frames = [frame(0, 0, 100), frame(1, 50, 150)];
        assert_eq!(compute_self_weights(&frames), vec![50, 100]);
    }

    #[test]
    fn rect_geometry_caps_gap_and_radius_for_wide_frames() {
        let (x, width, rx) = rect_geometry(10.0, 100.0);
        assert_close(x, 10.65);
        assert_close(width, 98.7);
        assert_close(rx, 3.0);
    }

    #[test]
    fn rect_geometry_scales_proportionally_for_narrow_frames() {
        let (x, width, rx) = rect_geometry(10.0, 2.0);
        assert_close(x, 10.14);
        assert_close(width, 1.72);
        assert_close(rx, 0.3);
    }

    #[test]
    fn rect_geometry_zero_width() {
        let (x, width, rx) = rect_geometry(5.0, 0.0);
        assert_close(x, 5.0);
        assert_close(width, 0.0);
        assert_close(rx, 0.0);
    }

    #[test]
    fn rect_geometry_clamps_negative_width() {
        let (x, width, rx) = rect_geometry(5.0, -10.0);
        assert_close(x, 5.0);
        assert_close(width, 0.0);
        assert_close(rx, 0.0);
    }

    #[test]
    fn truncate_label_rejects_tiny_widths() {
        assert_eq!(truncate_label("main", 20.0, FONT_SIZE, FONT_WIDTH), None);
        assert_eq!(
            truncate_label("main", f64::NAN, FONT_SIZE, FONT_WIDTH),
            None
        );
    }

    #[test]
    fn truncate_label_keeps_full_label_when_it_fits() {
        assert_eq!(
            truncate_label("main", 100.0, FONT_SIZE, FONT_WIDTH),
            Some("main".to_owned())
        );
    }

    #[test]
    fn truncate_label_uses_single_ellipsis() {
        let name = "process_request_handler_with_timeout";
        let label = truncate_label(name, 100.0, FONT_SIZE, FONT_WIDTH).expect("label");
        assert!(label.ends_with('\u{2026}'));
        assert!(!label.contains(".."));
        assert_eq!(label.chars().count(), 13);
    }

    #[test]
    fn truncate_label_is_unicode_safe() {
        let label = truncate_label("日本語の関数名", 30.0, FONT_SIZE, FONT_WIDTH).expect("label");
        assert_eq!(label, "日本語\u{2026}");
    }

    #[test]
    fn truncate_label_preserves_task_id() {
        assert_eq!(
            truncate_label("task 27", 30.0, FONT_SIZE, FONT_WIDTH),
            Some("\u{2026}27".to_owned())
        );
    }

    #[test]
    fn truncate_label_task_id_returns_none_when_even_short_form_fits_not() {
        assert_eq!(truncate_label("task 27", 21.0, FONT_SIZE, FONT_WIDTH), None);
    }

    #[test]
    fn show_percent_for_wide_frame_with_short_label() {
        assert!(should_show_percent(300.0, "main", FONT_SIZE, FONT_WIDTH));
    }

    #[test]
    fn hide_percent_for_narrow_frame() {
        assert!(!should_show_percent(150.0, "main", FONT_SIZE, FONT_WIDTH));
    }

    #[test]
    fn hide_percent_when_label_leaves_little_room() {
        let label = "process_request_handler";
        assert!(approx_text_width(label, FONT_SIZE, FONT_WIDTH) > 200.0 - 83.0);
        assert!(!should_show_percent(200.0, label, FONT_SIZE, FONT_WIDTH));
    }

    #[test]
    fn aria_label_matches_wave1_format() {
        let label = format_aria_label("main", "1.5 ms", 12.5, "0.5 ms", 4.17, "samples");
        assert_eq!(
            label,
            "main, inclusive 1.5 ms samples 12.50%, self 0.5 ms samples 4.17%"
        );
    }

    #[test]
    fn char_px_matches_font_metrics() {
        assert_close(CHAR_PX, 7.2);
        assert_close(
            approx_text_width("abcd", FONT_SIZE, FONT_WIDTH),
            4.0 * CHAR_PX,
        );
        assert_close(approx_text_width("", FONT_SIZE, FONT_WIDTH), 0.0);
        assert_close(approx_text_width("abc", 0.0, FONT_WIDTH), 0.0);
    }
}
