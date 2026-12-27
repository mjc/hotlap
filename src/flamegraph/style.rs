//! Shared layout, palette, SVG, and CSS helpers for Hot Lap flamegraph output.

use std::fmt::Write as _;

/// Default width of a rendered flamegraph image.
pub(crate) const DEFAULT_IMAGE_WIDTH: usize = 1200;
/// Default height of one flamegraph frame row.
pub(crate) const DEFAULT_FRAME_HEIGHT: usize = 24;
/// Default font size for frame labels.
pub(crate) const DEFAULT_FONT_SIZE: usize = 12;
/// Default ratio of glyph width to font size for monospace labels.
pub(crate) const DEFAULT_FONT_WIDTH: f64 = 0.59;
/// Minimum rendered frame width in pixels.
pub(crate) const DEFAULT_MIN_WIDTH: f64 = 0.01;
/// Horizontal padding around the flamegraph plot.
pub(crate) const XPAD: usize = 24;
/// Vertical inset applied to each frame rectangle.
pub(crate) const RECT_INSET_Y: f64 = 0.75;
/// Maximum horizontal gap, in pixels, between adjacent frames.
pub(crate) const MAX_GAP_PX: f64 = 1.3;
/// Maximum corner radius, in pixels, for frame rectangles.
pub(crate) const MAX_RX_PX: f64 = 3.0;
/// Root frame fill in the light theme.
pub(crate) const BASE_FILL_LIGHT: &str = "#35495e";
/// Warm palette used for ordinary CPU and call-path frames.
pub(crate) const WARM_PALETTE: [&str; 9] = [
    "#ffbb72", "#ff9876", "#ffd393", "#f39183", "#fba363", "#f7b69a", "#ffc966", "#fb998e",
    "#ffb75e",
];
/// Cool palette used for scheduling and queue-wait frames.
pub(crate) const COOL_PALETTE: [&str; 9] = [
    "#83d0d3", "#a6c5e6", "#86c2e8", "#97d9c7", "#9bd7e9", "#b7c6ed", "#a8ddd1", "#88b6dc",
    "#90ced4",
];

const SANS_FONT: &str = r#"-apple-system,BlinkMacSystemFont,"Segoe UI",Arial,sans-serif"#;
const DARK_TOKENS: &str = "--paper:#141c28; --ink:#edf2fa; --soft:#b4c2d3; --line:#364458; --mist:#202c3c; --grid:#273446; --accent:#ffac82; --ring:#8acaff; --match:#104fab; --base:#40536e; --frame-ink:#211a21; --err:#ffac82;";

/// Color family used for a flamegraph lane.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum FramePalette {
    /// Warm colors for ordinary work.
    #[default]
    Warm,
    /// Cool colors for scheduling and queue waits.
    Cool,
}

/// Selects the palette for a lane from its stable lane ID.
#[must_use]
pub(crate) fn palette_for_lane(lane_id: &str) -> FramePalette {
    if lane_id.contains("scheduled") || lane_id.contains("queue_wait") {
        FramePalette::Cool
    } else {
        FramePalette::Warm
    }
}

/// Picks a deterministic palette entry for a frame name.
///
/// Passing the previous sibling's palette index advances to the next entry so
/// adjacent frames with colliding hashes remain visually distinct.
#[must_use]
pub(crate) fn palette_color(
    name: &str,
    palette: FramePalette,
    prev_index: Option<usize>,
) -> (usize, &'static str) {
    let colors = match palette {
        FramePalette::Warm => &WARM_PALETTE,
        FramePalette::Cool => &COOL_PALETTE,
    };
    let mut index = usize::try_from(fnv1a_mixed(name) % 9).unwrap_or_default();
    if prev_index == Some(index) {
        index = (index + 1) % colors.len();
    }
    (index, colors[index])
}

/// Computes a frame fill while preserving differential and marker semantics.
///
/// Returns the palette index when a palette color was chosen, or `None` for
/// root, placeholder, and differential fills.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub(crate) fn frame_fill(
    raw_function: &str,
    display_name: &str,
    delta: Option<i128>,
    delta_max: u128,
    negate_differentials: bool,
    is_root: bool,
    palette: FramePalette,
    prev_palette_index: Option<usize>,
) -> (Option<usize>, String) {
    if is_root {
        return (None, BASE_FILL_LIGHT.to_owned());
    }
    if raw_function == "--" {
        return (None, "rgb(160,160,160)".to_owned());
    }
    if raw_function == "-" {
        return (None, "rgb(200,200,200)".to_owned());
    }
    if let Some(raw_delta) = delta {
        let delta = if negate_differentials {
            -raw_delta
        } else {
            raw_delta
        };
        let (red, green, blue) = color_scale(delta, delta_max);
        return (None, format!("rgb({red},{green},{blue})"));
    }
    let (index, color) = palette_color(display_name, palette, prev_palette_index);
    (Some(index), color.to_owned())
}

/// Maps a signed differential value onto a blue-white-red scale.
#[must_use]
pub(crate) fn color_scale(value: i128, max: u128) -> (u8, u8, u8) {
    if value == 0 || max == 0 {
        return (250, 250, 250);
    }
    let abs_value = value.unsigned_abs().min(max);
    let ratio = u128_as_f64(max - abs_value) / u128_as_f64(max);
    let channel = f64_to_u8_clamped(100.0 + 150.0 * ratio);
    if value > 0 {
        (255, channel, channel)
    } else {
        (channel, channel, 255)
    }
}

/// Renders the three-stripe Hot Lap flame mark at the given origin.
#[must_use]
pub(crate) fn logo_svg(x: f64, y: f64) -> String {
    format!(
        r##"<g transform="translate({x:.1},{y:.1})" aria-hidden="true"><path fill="#ed582e" d="M0 22 11 0h8L8 22Z"/><path fill="#fa8c43" d="M11 22 19 6h8l-8 16Z"/><path fill="#ffc15a" d="m22 22 5-10h7l-5 10Z"/></g>"##
    )
}

/// Renders the magnifying glass icon inside the search control.
#[must_use]
pub(crate) fn search_icon_svg(x: f64, y: f64) -> String {
    format!(
        r#"<g class="ui-icon" transform="translate({x:.1},{y:.1}) scale(0.70)" aria-hidden="true"><circle cx="10" cy="10" r="7"/><path d="m15 15 6 6"/></g>"#
    )
}

/// Renders the circular reset-zoom arrow icon.
#[must_use]
pub(crate) fn reset_icon_svg(x: f64, y: f64) -> String {
    format!(
        r#"<g class="ui-icon" transform="translate({x:.1},{y:.1}) scale(0.68)" aria-hidden="true"><path d="M4 10a8 8 0 1 1 2 8M4 4v6h6"/></g>"#
    )
}

/// Renders the sun/moon icon paths toggled by CSS light/dark theme classes.
#[must_use]
pub(crate) fn theme_icon_svg(x: f64, y: f64) -> String {
    format!(
        r#"<g class="ui-icon" transform="translate({x:.1},{y:.1}) scale(0.72)" aria-hidden="true"><path class="moon" d="M21 14A9 9 0 0 1 10 3a9 9 0 1 0 11 11Z"/><g class="sun"><circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5"/></g></g>"#
    )
}

/// Renders the accent lane icon matching the interactive comp.
#[must_use]
pub(crate) fn lane_icon_svg(lane_id: &str, x: f64, y: f64) -> String {
    let path = match palette_for_lane(lane_id) {
        FramePalette::Warm => "M2 12h5l3-9 4 18 3-9h5",
        FramePalette::Cool => "M3 6h18M3 12h14M3 18h10",
    };
    format!(
        r#"<g class="lane-icon" transform="translate({x:.1},{y:.1}) scale(0.72)" aria-hidden="true"><path d="{path}"/></g>"#
    )
}

/// Renders a bordered keyboard shortcut keycap badge.
#[must_use]
pub(crate) fn keycap_svg(x: f64, y: f64, width: f64, label: &str) -> String {
    let text_x = x + width * 0.5;
    let text_y = y + 14.0;
    format!(
        r#"<rect class="keycap" x="{x:.1}" y="{y:.1}" width="{width:.1}" height="20" rx="4"/><text class="keycap-text" x="{text_x:.1}" y="{text_y:.1}" text-anchor="middle">{}</text>"#,
        escape_xml(label)
    )
}

/// Appends five vertical dashed gridlines spanning the plot height.
pub(crate) fn write_gridlines(out: &mut String, width: f64, height: f64) {
    for percent in [0_u8, 25, 50, 75, 100] {
        let x = width * f64::from(percent) / 100.0;
        write!(
            out,
            r#"<path class="grid" d="M{x:.3} 0v{height:.3}" stroke-dasharray="3 4"/>"#
        )
        .expect("writing SVG to a String cannot fail");
    }
}

/// Appends five percentage tick labels along a horizontal axis.
pub(crate) fn write_axis_labels(out: &mut String, x: f64, y: f64, width: f64) {
    for (percent, anchor) in [
        (0_u8, "start"),
        (25, "middle"),
        (50, "middle"),
        (75, "middle"),
        (100, "end"),
    ] {
        let tick_x = x + width * f64::from(percent) / 100.0;
        write!(
            out,
            r#"<text class="axis-label" x="{tick_x:.3}" y="{y:.3}" text-anchor="{anchor}">{percent}%</text>"#
        )
        .expect("writing SVG to a String cannot fail");
    }
}

/// Builds the stylesheet for a single-lane flamegraph.
#[must_use]
pub(crate) fn single_lane_css(
    font_type: &str,
    font_size: usize,
    uicolor: &str,
    stroke_color: &str,
) -> String {
    shared_css(font_type, font_size, uicolor, stroke_color)
}

/// Builds the stylesheet for a multi-lane flamegraph.
#[must_use]
pub(crate) fn multi_lane_css(
    font_type: &str,
    font_size: usize,
    uicolor: &str,
    stroke_color: &str,
) -> String {
    shared_css(font_type, font_size, uicolor, stroke_color)
}

fn shared_css(font_type: &str, font_size: usize, uicolor: &str, stroke_color: &str) -> String {
    let ink = css_ink(uicolor);
    let font_type = sanitized_font_type(font_type);
    let mut css = String::new();

    css.push_str("svg{--paper:#fff;--ink:");
    css.push_str(&ink);
    css.push_str(";--soft:#536477;--line:#dbe1e7;--mist:#f2f5f8;--grid:#e7ebef;--accent:#a73516;--ring:#085ac4;--match:#034fa6;--base:#35495e;--frame-ink:#211a21;--err:#a73516;}");

    css.push_str("@media (prefers-color-scheme: dark) { svg:not(.light) { ");
    css.push_str(DARK_TOKENS);
    css.push_str(" } }");
    css.push_str("svg.dark { ");
    css.push_str(DARK_TOKENS);
    css.push('}');

    css.push_str("svg{font-family:");
    css.push_str(SANS_FONT);
    write!(
        css,
        ";font-size:{font_size}px;font-variant-numeric:tabular-nums;"
    )
    .expect("writing CSS to a String cannot fail");
    css.push('}');

    css.push_str(".paper{fill:var(--paper)}.rule{stroke:var(--line);fill:none}.rule-thick{stroke:var(--line);stroke-width:2;fill:none}.grid{stroke:var(--grid);fill:none}.sub,.axis-label{fill:var(--soft);font-size:13px}.axis-label{font-size:11px;font-weight:550}.brand{font-size:21px;font-weight:760;letter-spacing:-0.8px;fill:var(--ink)}.brand-sub{font-size:15px;font-weight:520;letter-spacing:-0.15px;fill:var(--soft)}#title,.heading{font-size:26px;font-weight:660;letter-spacing:-0.7px;fill:var(--ink)}#subtitle{font-size:13px;fill:var(--soft)}.lane-title{font-size:16px;font-weight:650;letter-spacing:-0.25px;fill:var(--ink)}.lane-total,.total-label{font-size:13px;font-weight:600;fill:var(--ink)}.status-bg{fill:var(--mist)}.status-symbol{font-family:ui-monospace,\"SFMono-Regular\",Menlo,Consolas,");
    css.push_str(&font_type);
    css.push_str(";font-size:13px;font-weight:600;fill:var(--ink)}.metric-label{font-size:13px;fill:var(--soft)}.metric-val{font-size:13px;font-weight:650;fill:var(--ink)}.metric-pct{font-size:13px;fill:var(--soft)}.footer-note{font-size:12px;fill:var(--soft)}.key-label{font-size:12px;fill:var(--soft)}.keycap{fill:var(--paper);stroke:var(--line)}.keycap-text{font-family:ui-monospace,\"SFMono-Regular\",Menlo,Consolas,");
    css.push_str(&font_type);
    css.push_str(";font-size:11px;fill:var(--soft)}#details,.lane-details{font-size:12px;fill:var(--ink)}#matched,.lane-matched{font-size:13px;fill:var(--soft)}.error{fill:var(--err)}.ui-icon{fill:none;stroke:var(--soft);stroke-width:1.8;stroke-linecap:round;stroke-linejoin:round}.lane-icon{fill:none;stroke:var(--accent);stroke-width:1.8;stroke-linecap:round;stroke-linejoin:round}.control{fill:var(--ink);font-size:13px;font-weight:550;cursor:pointer}.search-placeholder{fill:var(--soft);font-size:13px}.search-box{cursor:text;outline:none}.search-box rect.control-box{fill:var(--paper);stroke:var(--line)}.search-box:hover rect.control-box{stroke:var(--soft)}.search-box:focus-visible rect.control-box{stroke:var(--ring);stroke-width:2.5}.control-group{cursor:pointer;outline:none}.control-group.control-disabled{opacity:0.55;cursor:default}.control-box{fill:var(--paper);stroke:var(--line)}.control-group:hover .control-box{fill:var(--mist)}.control-group.control-disabled:hover .control-box{fill:var(--paper)}.control-group:focus-visible .control-box{stroke:var(--ring);stroke-width:2.5}.control-group:hover .ui-icon{stroke:var(--ink)}.moon{display:inline}.sun{display:none}@media (prefers-color-scheme: dark){svg:not(.light) .moon{display:none}svg:not(.light) .sun{display:inline}}svg.dark .moon{display:none}svg.dark .sun{display:inline}svg.light .moon{display:inline}svg.light .sun{display:none}");

    css.push_str("#frames g, .lane-frames g{cursor:zoom-in;outline:none}");
    css.push_str(
        "#frames g text, .lane-frames g text{font-family:ui-monospace,\"SFMono-Regular\",Menlo,Consolas,",
    );
    css.push_str(&font_type);
    write!(
        css,
        ";font-size:{font_size}px;font-weight:500;fill:var(--frame-ink);pointer-events:none}}"
    )
    .expect("writing CSS to a String cannot fail");
    css.push_str("#frames g .pc, .lane-frames g .pc{font-family:");
    css.push_str(SANS_FONT);
    css.push_str(";font-size:11px;font-weight:600}");

    css.push_str("#frames g.base rect, .lane-frames g.base rect{fill:var(--base)}#frames g.base text, .lane-frames g.base text, #frames g.found text, .lane-frames g.found text{fill:#fff}#frames g.found rect, .lane-frames g.found rect{fill:var(--match)}.parent,.ancestor{opacity:0.55;cursor:zoom-out}.hide{display:none}");
    css.push_str(
        "#frames g:hover rect, .lane-frames g:hover rect{stroke:var(--ink);stroke-width:2}",
    );
    css.push_str(
        "#frames g:focus-visible rect, .lane-frames g:focus-visible rect{stroke:var(--ring);stroke-width:3}",
    );
    css.push_str(
        "#frames g.found:hover rect, .lane-frames g.found:hover rect, #frames g.found:focus-visible rect, .lane-frames g.found:focus-visible rect{stroke:var(--ink)}",
    );

    if stroke_color != "none" {
        let stroke = sanitize_css_value(stroke_color);
        let stroke = if stroke.is_empty() {
            "none"
        } else {
            stroke.as_str()
        };
        write!(
            css,
            "#frames rect, .lane-frames rect {{ stroke:{stroke}; }}"
        )
        .expect("writing CSS to a String cannot fail");
    }

    css
}

fn css_ink(uicolor: &str) -> String {
    if uicolor.is_empty() || uicolor == "#000000" {
        return "#17293c".to_owned();
    }
    let sanitized = sanitize_css_value(uicolor);
    if sanitized.is_empty() {
        "#17293c".to_owned()
    } else {
        sanitized
    }
}

fn sanitized_font_type(font_type: &str) -> String {
    let sanitized = sanitize_css_value(font_type);
    if sanitized.is_empty() {
        "monospace".to_owned()
    } else {
        sanitized
    }
}

fn sanitize_css_value(value: &str) -> String {
    value
        .chars()
        .filter(|&ch| {
            is_xml_1_0_char(ch)
                && (ch.is_ascii_alphanumeric()
                    || matches!(
                        ch,
                        '#' | '(' | ')' | ',' | '.' | '%' | '+' | '-' | '_' | ' '
                    ))
        })
        .collect()
}

/// Returns whether a character is permitted in XML 1.0 content.
#[must_use]
pub(crate) fn is_xml_1_0_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n'
            | '\r'
            | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}'
    )
}

/// Escapes text for XML content while dropping characters XML 1.0 forbids.
#[must_use]
pub(crate) fn escape_xml(input: &str) -> String {
    let sanitized: String = input.chars().filter(|&ch| is_xml_1_0_char(ch)).collect();
    let escaped = quick_xml::escape::escape(&sanitized);
    if escaped.as_bytes().contains(&b'\r') {
        escaped.replace('\r', "&#13;")
    } else {
        escaped.into_owned()
    }
}

/// Escapes text for a JavaScript string literal embedded in an SVG script.
#[must_use]
pub(crate) fn escape_js_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            // Prevent premature CDATA termination inside <script><![CDATA[...]]></script>.
            ']' if out.ends_with(']') => out.push_str("\\u005d"),
            ch if !is_xml_1_0_char(ch) => {
                write!(out, "\\u{:04x}", u32::from(ch))
                    .expect("writing an escape to a String cannot fail");
            }
            _ => out.push(ch),
        }
    }
    out
}

fn fnv1a_mixed(name: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // Mix bits before reducing to a small palette index.
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash
}

fn u128_as_f64(value: u128) -> f64 {
    const TWO_POW_64: f64 = 4_294_967_296.0 * 4_294_967_296.0;
    let high = u64::try_from(value >> 64).expect("upper 64 bits");
    let low = u64::try_from(value & u128::from(u64::MAX)).expect("lower 64 bits");
    u64_as_f64(high).mul_add(TWO_POW_64, u64_as_f64(low))
}

fn u64_as_f64(value: u64) -> f64 {
    let high = u32::try_from(value >> 32).expect("upper 32 bits");
    let low = u32::try_from(value & u64::from(u32::MAX)).expect("lower 32 bits");
    f64::from(high).mul_add(4_294_967_296.0, f64::from(low))
}

fn f64_to_u8_clamped(value: f64) -> u8 {
    let clamped = value.clamp(0.0, 255.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        clamped.round() as u8
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BASE_FILL_LIGHT, COOL_PALETTE, FramePalette, WARM_PALETTE, color_scale, escape_js_string,
        escape_xml, frame_fill, is_xml_1_0_char, logo_svg, multi_lane_css, palette_color,
        palette_for_lane, single_lane_css, write_axis_labels, write_gridlines,
    };

    fn assert_xml_fragment(fragment: &str) {
        let wrapped = format!(r#"<svg xmlns="http://www.w3.org/2000/svg">{fragment}</svg>"#);
        roxmltree::Document::parse(&wrapped).expect("fragment should be well-formed XML");
    }

    #[test]
    fn palette_for_lane_routes_scheduling_and_queue_waits_to_cool() {
        assert_eq!(palette_for_lane("tasks_scheduled"), FramePalette::Cool);
        assert_eq!(palette_for_lane("worker_scheduled"), FramePalette::Cool);
        assert_eq!(palette_for_lane("queue_wait"), FramePalette::Cool);
        assert_eq!(palette_for_lane("tasks_running"), FramePalette::Warm);
        assert_eq!(palette_for_lane("tcp_v4_rcv"), FramePalette::Warm);
    }

    #[test]
    fn palette_color_is_deterministic_and_uses_the_selected_palette() {
        let first = palette_color("alpha", FramePalette::Warm, None);
        let second = palette_color("alpha", FramePalette::Warm, None);
        assert_eq!(first, second);
        assert!(first.0 < WARM_PALETTE.len());
        assert_eq!(first.1, WARM_PALETTE[first.0]);

        let cool = palette_color("alpha", FramePalette::Cool, None);
        assert!(cool.0 < COOL_PALETTE.len());
        assert_eq!(cool.1, COOL_PALETTE[cool.0]);
    }

    #[test]
    fn palette_color_advances_past_a_previous_sibling_index() {
        let base = palette_color("collision", FramePalette::Warm, None);
        let next = palette_color("collision", FramePalette::Warm, Some(base.0));
        assert_eq!(next.0, (base.0 + 1) % WARM_PALETTE.len());
        assert_ne!(next.0, base.0);
    }

    #[test]
    fn frame_fill_handles_root_and_placeholder_markers() {
        assert_eq!(
            frame_fill(
                "all",
                "all",
                Some(7),
                10,
                false,
                true,
                FramePalette::Warm,
                None
            ),
            (None, BASE_FILL_LIGHT.to_owned())
        );
        assert_eq!(
            frame_fill(
                "--",
                "unknown",
                None,
                0,
                false,
                false,
                FramePalette::Warm,
                None
            ),
            (None, "rgb(160,160,160)".to_owned())
        );
        assert_eq!(
            frame_fill(
                "-",
                "hidden",
                None,
                0,
                false,
                false,
                FramePalette::Warm,
                None
            ),
            (None, "rgb(200,200,200)".to_owned())
        );
    }

    #[test]
    fn frame_fill_handles_differential_colors() {
        assert_eq!(
            frame_fill(
                "f",
                "f",
                Some(10),
                10,
                false,
                false,
                FramePalette::Warm,
                None
            ),
            (None, "rgb(255,100,100)".to_owned())
        );
        assert_eq!(
            frame_fill(
                "f",
                "f",
                Some(-10),
                10,
                false,
                false,
                FramePalette::Warm,
                None
            ),
            (None, "rgb(100,100,255)".to_owned())
        );
        assert_eq!(
            frame_fill(
                "f",
                "f",
                Some(0),
                10,
                false,
                false,
                FramePalette::Warm,
                None
            ),
            (None, "rgb(250,250,250)".to_owned())
        );
        assert_eq!(
            frame_fill(
                "f",
                "f",
                Some(-10),
                10,
                true,
                false,
                FramePalette::Warm,
                None
            ),
            (None, "rgb(255,100,100)".to_owned())
        );
    }

    #[test]
    fn frame_fill_uses_palette_colors_for_ordinary_frames() {
        let expected = palette_color("display", FramePalette::Warm, None);
        let (index, fill) = frame_fill(
            "f",
            "display",
            None,
            0,
            false,
            false,
            FramePalette::Warm,
            None,
        );
        assert_eq!(index, Some(expected.0));
        assert_eq!(fill, expected.1);

        let previous = palette_color("display", FramePalette::Cool, None);
        let (index, fill) = frame_fill(
            "f",
            "display",
            None,
            0,
            false,
            false,
            FramePalette::Cool,
            Some(previous.0),
        );
        assert_eq!(index, Some((previous.0 + 1) % COOL_PALETTE.len()));
        assert_eq!(fill, COOL_PALETTE[(previous.0 + 1) % COOL_PALETTE.len()]);
    }

    #[test]
    fn color_scale_returns_exact_anchor_colors() {
        assert_eq!(color_scale(0, 10), (250, 250, 250));
        assert_eq!(color_scale(10, 10), (255, 100, 100));
        assert_eq!(color_scale(-10, 10), (100, 100, 255));
        assert_eq!(color_scale(10, 0), (250, 250, 250));
        assert_eq!(color_scale(20, 10), (255, 100, 100));
    }

    #[test]
    fn single_lane_css_contains_theme_and_frame_rules() {
        let css = single_lane_css("monospace", 12, "#000000", "none");
        assert!(css.contains("@media (prefers-color-scheme: dark)"));
        assert!(css.contains("svg:not(.light)"));
        assert!(css.contains("svg.dark { --paper:#141c28;"));
        assert!(css.contains("--ink:#17293c;"));
        assert!(css.contains("#frames g:focus-visible rect"));
        assert!(css.contains(".lane-frames g:focus-visible rect"));
        assert!(css.contains("#frames g.base rect, .lane-frames g.base rect{fill:var(--base)}"));
        assert!(css.contains("#frames g.found rect, .lane-frames g.found rect{fill:var(--match)}"));
        assert!(css.contains("#frames g.base text, .lane-frames g.base text"));
        assert!(css.contains("font-size:12px"));
        assert!(css.contains("ui-monospace"));
        assert!(!css.contains("]]>"));
    }

    #[test]
    fn multi_lane_css_contains_lane_rules() {
        let css = multi_lane_css("Menlo", 11, "#000000", "none");
        assert!(css.contains(".lane-frames g text{"));
        assert!(css.contains(".lane-title{"));
        assert!(css.contains("font-size:11px"));
    }

    #[test]
    fn css_honors_custom_ink_and_stroke_colors() {
        let css = single_lane_css("monospace", 12, "#abcdef", "#123456");
        assert!(css.contains("--ink:#abcdef;"));
        assert!(css.contains("#frames rect, .lane-frames rect { stroke:#123456; }"));
    }

    #[test]
    fn css_rejects_markup_from_custom_values() {
        let css = single_lane_css("bad<script>", 12, "red;}</style>", "url(<bad>)");
        assert!(!css.contains("</style>"));
        assert!(!css.contains('<'));
        assert!(!css.contains("]]>"));
    }

    #[test]
    fn logo_svg_is_translated_and_well_formed() {
        let logo = logo_svg(24.0, 21.0);
        assert!(logo.contains(r#"transform="translate(24.0,21.0)""#));
        assert!(logo.contains(r##"fill="#ed582e""##));
        assert!(logo.contains(r##"fill="#fa8c43""##));
        assert!(logo.contains(r##"fill="#ffc15a""##));
        assert!(logo.contains("M0 22 11 0h8L8 22Z"));
        assert_xml_fragment(&logo);
    }

    #[test]
    fn gridlines_cover_the_full_width_and_are_well_formed() {
        let mut out = String::new();
        write_gridlines(&mut out, 100.0, 50.0);
        assert_eq!(out.matches(r#"class="grid""#).count(), 5);
        assert!(out.contains("M0.000 0v50.000"));
        assert!(out.contains("M100.000 0v50.000"));
        assert!(out.contains(r#"stroke-dasharray="3 4""#));
        assert_xml_fragment(&out);
    }

    #[test]
    fn axis_labels_cover_all_ticks_and_are_well_formed() {
        let mut out = String::new();
        write_axis_labels(&mut out, 24.0, 60.0, 100.0);
        assert_eq!(out.matches("axis-label").count(), 5);
        assert!(out.contains(r#"text-anchor="start">0%</text>"#));
        assert!(out.contains(r#"text-anchor="middle">50%</text>"#));
        assert!(out.contains(r#"text-anchor="end">100%</text>"#));
        assert!(out.contains(r#"x="124.000""#));
        assert_xml_fragment(&out);
    }

    #[test]
    fn xml_character_filter_matches_xml_1_0_ranges() {
        assert!(is_xml_1_0_char('\t'));
        assert!(is_xml_1_0_char('\n'));
        assert!(is_xml_1_0_char(' '));
        assert!(is_xml_1_0_char('\u{10000}'));
        assert!(!is_xml_1_0_char('\u{0}'));
        assert!(!is_xml_1_0_char('\u{1f}'));
        assert!(!is_xml_1_0_char('\u{fffe}'));
    }

    #[test]
    fn escape_xml_filters_controls_and_escapes_markup() {
        let escaped = escape_xml("<tag attr=\"v\">&'\r\u{0}\u{1}</tag>");
        assert!(escaped.contains("&lt;tag"));
        assert!(escaped.contains("&amp;"));
        assert!(escaped.contains("&#13;"));
        assert!(!escaped.contains('\u{0}'));
        assert!(!escaped.contains('\u{1}'));
        assert!(!escaped.contains('\r'));
        assert_eq!(escape_xml("a\u{0}b"), "ab");
        assert_eq!(escape_xml("plain"), "plain");
        assert_eq!(escape_xml("\u{1f600}"), "\u{1f600}");
    }

    #[test]
    fn escape_js_string_handles_quotes_newlines_and_cdata_markers() {
        assert_eq!(
            escape_js_string("a\\b\"c\n\r\u{2028}\u{2029}]]>\u{0}"),
            "a\\\\b\\\"c\\n\\r\\u2028\\u2029]\\u005d>\\u0000"
        );
        assert_eq!(escape_js_string("plain"), "plain");
    }
}
