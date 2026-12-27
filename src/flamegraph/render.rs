use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, Read, Write};

use crate::flamegraph::layout::{
    FrameInterval, compute_self_weights, format_aria_label, rect_geometry, should_show_percent,
    truncate_label,
};
use crate::flamegraph::style::{
    DEFAULT_FONT_SIZE, DEFAULT_FONT_WIDTH, DEFAULT_FRAME_HEIGHT, DEFAULT_IMAGE_WIDTH,
    DEFAULT_MIN_WIDTH, FramePalette, RECT_INSET_Y, XPAD, escape_js_string, escape_xml, frame_fill,
    keycap_svg, lane_icon_svg, logo_svg, multi_lane_css, palette_for_lane, reset_icon_svg,
    search_icon_svg, single_lane_css, theme_icon_svg, write_axis_labels, write_gridlines,
};
use crate::flamegraph::viewer::{MULTI_LANE_VIEWER_JS, SINGLE_LANE_VIEWER_JS};
use crate::folded::deannotate;

#[cfg(test)]
use crate::flamegraph::style::color_scale;

const ERROR_MESSAGE: &str = "ERROR: No valid input provided to flamegraph";
const DEFAULT_SUBTITLE_MULTI: &str =
    "Each lane has its own scale. Totals are not summed across lanes.";
const HEADER_RULE_Y: usize = 64;
const TITLE_Y: usize = 104;
const SUBTITLE_Y: usize = 126;
const TOOLBAR_Y: usize = 144;
const TOOLBAR_HEIGHT: usize = 36;
const FRAMES_TOP_PAD: usize = 16;
const STATUS_BAR_HEIGHT: usize = 53;
const FOOTER_HEIGHT: usize = 34;

/// Direction of stack growth in the rendered SVG.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Direction {
    /// Root frame at the bottom, growing upward (standard flamegraph).
    #[default]
    Straight,
    /// Root frame at the top, growing downward (icicle graph).
    Inverted,
}

/// Configuration for Hot Lap's native folded-stacks-to-SVG flamegraph renderer.
///
/// Covers the production rendering surface (title, subtitle, unit label,
/// straight/inverted layout, single- and two-column differential stacks,
/// minimum-width pruning, deterministic hot/differential coloring, and an
/// interactive SVG viewer). Optional Inferno CLI features (`nameattr`,
/// `palette_map`, language-specific palettes, `base`, `flame_chart`,
/// `reverse_stack_order`, `no_sort`) are intentionally out of scope.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderOptions {
    pub title: String,
    pub subtitle: Option<String>,
    pub count_name: String,
    pub name_type: String,
    pub direction: Direction,
    pub image_width: usize,
    pub frame_height: usize,
    pub min_width: f64,
    pub font_type: String,
    pub font_size: usize,
    pub font_width: f64,
    pub factor: f64,
    pub negate_differentials: bool,
    pub search_color: String,
    pub uicolor: String,
    pub stroke_color: String,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            title: crate::flamegraph::INFERNO_DEFAULT_TITLE.to_owned(),
            subtitle: None,
            count_name: "samples".to_owned(),
            name_type: "Function:".to_owned(),
            direction: Direction::Straight,
            image_width: DEFAULT_IMAGE_WIDTH,
            frame_height: DEFAULT_FRAME_HEIGHT,
            min_width: DEFAULT_MIN_WIDTH,
            font_type: "monospace".to_owned(),
            font_size: DEFAULT_FONT_SIZE,
            font_width: DEFAULT_FONT_WIDTH,
            factor: 1.0,
            negate_differentials: false,
            search_color: "#e600e6".to_owned(),
            uicolor: "#000000".to_owned(),
            stroke_color: "none".to_owned(),
        }
    }
}

struct OpenFrame {
    start_time: u64,
    delta: Option<i128>,
}

struct TimedFrame<'a> {
    function: &'a str,
    depth: usize,
    start_time: u64,
    end_time: u64,
    delta: Option<i128>,
}

struct MergedStacks<'a> {
    frames: Vec<TimedFrame<'a>>,
    total_time: u64,
    delta_max: u128,
}

/// One independent flamegraph lane rendered inside a multi-lane SVG.
///
/// Each lane keeps its own scope, unit label, and 0–100% width scale so
/// incompatible measurements (for example, OS-thread samples and task poll
/// nanoseconds) are never summed together.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FlamegraphLane {
    pub id: String,
    pub title: String,
    pub scope: String,
    pub unit: String,
    pub count_name: String,
    pub folded_stacks: String,
}

struct PreparedLane<'a> {
    lane: &'a FlamegraphLane,
    kept: Vec<(TimedFrame<'a>, u64)>,
    total_time: u64,
    delta_max: u128,
    header_y: usize,
    controls_y: usize,
    frames_y: usize,
    frames_height: usize,
    axis_y: usize,
    status_y: usize,
}

struct FrameGroupParams<'a> {
    total_time: u64,
    delta_max: u128,
    frames_height: usize,
    frames_width_f64: f64,
    direction: Direction,
    count_name: &'a str,
    palette: FramePalette,
    lane_id: Option<&'a str>,
}

struct SvgDocumentHeader<'a> {
    image_width: usize,
    image_height: usize,
    title: &'a str,
    subtitle: &'a str,
    css: &'a str,
    script_globals: &'a str,
    viewer_js: &'a str,
}

struct StatusSummary {
    name: String,
    inc_val: String,
    inc_pct: String,
    self_val: String,
    self_pct: String,
}

fn default_status_summary(
    kept: &[(TimedFrame<'_>, u64)],
    total_time: u64,
    factor: f64,
    count_name: &str,
    lane_id: Option<&str>,
) -> StatusSummary {
    let target = kept.get(1).or_else(|| kept.first());
    let Some((frame, self_weight)) = target else {
        return StatusSummary {
            name: "all".to_owned(),
            inc_val: format!("0 {count_name}"),
            inc_pct: "0.00%".to_owned(),
            self_val: format!("0 {count_name}"),
            self_pct: "0.00%".to_owned(),
        };
    };
    let is_root = frame.function.is_empty() && frame.depth == 0;
    let mut decoded = String::new();
    let name = resolve_display_name(frame.function, is_root, lane_id, &mut decoded).to_owned();
    let inc = frame.end_time.saturating_sub(frame.start_time);
    let denom = count_as_f64(total_time.max(1));
    StatusSummary {
        name,
        inc_val: format!("{} {count_name}", format_grouped_samples(inc, factor)),
        inc_pct: format!("{:.2}%", 100.0 * count_as_f64(inc) / denom),
        self_val: format!(
            "{} {count_name}",
            format_grouped_samples(*self_weight, factor)
        ),
        self_pct: format!("{:.2}%", 100.0 * count_as_f64(*self_weight) / denom),
    }
}

fn write_status_card<W: Write>(
    writer: &mut W,
    status_y: usize,
    frames_width: usize,
    right_x: usize,
    suffix: &str,
    summary: &StatusSummary,
) -> io::Result<()> {
    let text_y = status_y + 31;
    let metrics_x = right_x.saturating_sub(16);
    let name_x = XPAD + 16;
    writeln!(
        writer,
        r#"<rect class="status-bg" x="{XPAD}" y="{status_y}" width="{frames_width}" height="{STATUS_BAR_HEIGHT}" rx="7" ry="7"/>
<text id="details-name{suffix}" class="status-symbol" x="{name_x}" y="{text_y}">{name}</text>
<text id="details-metrics{suffix}" x="{metrics_x}" y="{text_y}" text-anchor="end"><tspan class="metric-label">Inclusive</tspan><tspan id="details-inc-val{suffix}" class="metric-val" dx="8">{inc_val}</tspan><tspan id="details-inc-pct{suffix}" class="metric-pct" dx="8">{inc_pct}</tspan><tspan class="metric-label" dx="22">Self</tspan><tspan id="details-self-val{suffix}" class="metric-val" dx="8">{self_val}</tspan><tspan id="details-self-pct{suffix}" class="metric-pct" dx="8">{self_pct}</tspan></text>
<text id="details{suffix}" class="hide" x="{name_x}" y="{text_y}">{name}</text>"#,
        name = escape_xml(&summary.name),
        inc_val = escape_xml(&summary.inc_val),
        inc_pct = escape_xml(&summary.inc_pct),
        self_val = escape_xml(&summary.self_val),
        self_pct = escape_xml(&summary.self_pct),
    )
}

fn write_toolbar<W: Write>(writer: &mut W, right_x: usize, count_text: &str) -> io::Result<()> {
    let search_w = 330;
    let search_icon = search_icon_svg(usize_as_f64(XPAD + 12), usize_as_f64(TOOLBAR_Y + 11));
    let keycap = keycap_svg(
        usize_as_f64(XPAD + search_w - 28),
        usize_as_f64(TOOLBAR_Y + 8),
        20.0,
        "/",
    );
    let placeholder_x = XPAD + 34;
    let text_y = TOOLBAR_Y + 23;
    let matched_x = XPAD + search_w + 16;
    let reset_w = 116;
    let reset_x = right_x.saturating_sub(reset_w);
    let reset_y = TOOLBAR_Y + 1;
    let reset_icon = reset_icon_svg(usize_as_f64(reset_x + 12), usize_as_f64(reset_y + 10));
    let reset_text_x = reset_x + 32;
    writeln!(
        writer,
        r#"<g id="search" class="search-box" role="button" tabindex="0" aria-label="Search frame names by regular expression">
<rect class="control-box" x="{XPAD}" y="{TOOLBAR_Y}" width="{search_w}" height="{TOOLBAR_HEIGHT}" rx="7" ry="7"/>
{search_icon}
<text class="search-placeholder" x="{placeholder_x}" y="{text_y}">Search frames</text>
{keycap}
</g>
<text id="matched" x="{matched_x}" y="{text_y}">{count_text}</text>
<g id="unzoom" class="control-group control-disabled" role="button" tabindex="0" aria-disabled="true" aria-label="Reset zoom">
<rect class="control-box" x="{reset_x}" y="{reset_y}" width="{reset_w}" height="34" rx="6" ry="6"/>
{reset_icon}
<text class="control" x="{reset_text_x}" y="{text_y}">Reset zoom</text>
</g>"#,
        count_text = escape_xml(count_text),
    )
}

fn write_footer<W: Write>(
    writer: &mut W,
    footer_y: usize,
    right_x: usize,
    note: &str,
) -> io::Result<()> {
    let key_y = usize_as_f64(footer_y.saturating_sub(14));
    let text_y = footer_y;
    let esc_reset_lbl = right_x;
    let esc_cap_x = esc_reset_lbl.saturating_sub(72);
    let zoom_lbl_x = esc_cap_x.saturating_sub(10);
    let enter_cap_x = zoom_lbl_x.saturating_sub(82);
    let inspect_lbl_x = enter_cap_x.saturating_sub(12);
    let right_arrow_x = inspect_lbl_x.saturating_sub(72);
    let left_arrow_x = right_arrow_x.saturating_sub(24);
    let caps = format!(
        "{}{}{}{}",
        keycap_svg(usize_as_f64(left_arrow_x), key_y, 20.0, "←"),
        keycap_svg(usize_as_f64(right_arrow_x), key_y, 20.0, "→"),
        keycap_svg(usize_as_f64(enter_cap_x), key_y, 44.0, "Enter"),
        keycap_svg(usize_as_f64(esc_cap_x), key_y, 32.0, "Esc"),
    );
    writeln!(
        writer,
        r#"<text class="footer-note" x="{XPAD}" y="{text_y}">{note}</text>
{caps}
<text class="key-label" x="{inspect_lbl_x}" y="{text_y}" text-anchor="end">Inspect</text>
<text class="key-label" x="{zoom_lbl_x}" y="{text_y}" text-anchor="end">Zoom</text>
<text class="key-label" x="{esc_reset_lbl}" y="{text_y}" text-anchor="end">Reset</text>"#,
        note = escape_xml(note),
    )
}

fn write_svg_document_header<W: Write>(
    writer: &mut W,
    header: &SvgDocumentHeader<'_>,
) -> io::Result<()> {
    let image_width = header.image_width;
    let image_height = header.image_height;
    let right_x = image_width.saturating_sub(XPAD);
    let title = escape_xml(header.title);
    let subtitle = escape_xml(header.subtitle);
    let logo = logo_svg(usize_as_f64(XPAD), 20.0);
    let brand_x = XPAD + 42;
    let divider_x = brand_x + 88;
    let brand_sub_x = divider_x + 14;
    let theme_w = 35;
    let theme_x = right_x.saturating_sub(theme_w);
    let theme_y = 14;
    let theme_icon = theme_icon_svg(usize_as_f64(theme_x + 9), usize_as_f64(theme_y + 8));
    writeln!(
        writer,
        r#"<?xml version="1.0" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg version="1.1" width="{image_width}" height="{image_height}" onload="init(evt)" viewBox="0 0 {image_width} {image_height}" role="img" aria-labelledby="svg-title svg-desc" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:fg="http://github.com/jonhoo/inferno">
<title id="svg-title">{title}</title>
<desc id="svg-desc">{subtitle}</desc>
<style type="text/css">
{css}
</style>
<script type="text/ecmascript"><![CDATA[
{globals}
{viewer_js}]]></script>
<rect class="paper" x="0" y="0" width="{image_width}" height="{image_height}"/>
{logo}
<text class="brand" x="{brand_x}" y="39">Hot Lap</text>
<path class="rule" d="M{divider_x} 21v21"/>
<text class="brand-sub" x="{brand_sub_x}" y="37">Flame graph</text>
<g id="theme-toggle" class="control-group" role="button" tabindex="0" aria-label="Switch theme">
<rect class="control-box" x="{theme_x}" y="{theme_y}" width="{theme_w}" height="34" rx="6" ry="6"/>
{theme_icon}
</g>
<path class="rule" d="M{XPAD} {HEADER_RULE_Y}H{right_x}"/>
<text id="title" x="{XPAD}" y="{TITLE_Y}">{title}</text>
<text id="subtitle" class="sub" x="{XPAD}" y="{SUBTITLE_Y}">{subtitle}</text>"#,
        css = header.css,
        globals = header.script_globals,
        viewer_js = header.viewer_js,
    )
}

fn prepare_lanes<'a>(
    options: &RenderOptions,
    lanes: &'a [FlamegraphLane],
) -> io::Result<(Vec<PreparedLane<'a>>, usize)> {
    let lane_header_height = 42;
    let lane_gap = 22;
    let mut cursor_y = TOOLBAR_Y + TOOLBAR_HEIGHT + FRAMES_TOP_PAD;
    let mut prepared = Vec::new();

    for lane in lanes {
        let mut cleaned: Vec<&str> = lane
            .folded_stacks
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("# "))
            .collect();
        cleaned.sort_unstable();
        if cleaned.is_empty() {
            continue;
        }
        let merged = merge_frames(&cleaned, false)?;
        if merged.total_time == 0 {
            continue;
        }
        let (kept, depthmax) =
            filter_and_sort_frames(&merged.frames, merged.total_time, options.min_width);
        let frames_height = depthmax
            .checked_add(1)
            .and_then(|levels| levels.checked_mul(options.frame_height))
            .ok_or_else(layout_overflow)?;
        let header_y = cursor_y + 24;
        let controls_y = cursor_y + 24;
        let frames_y = cursor_y + lane_header_height;
        let axis_y = frames_y + frames_height + 16;
        let status_y = axis_y + 12;
        cursor_y = status_y + STATUS_BAR_HEIGHT + lane_gap;
        prepared.push(PreparedLane {
            lane,
            kept,
            total_time: merged.total_time,
            delta_max: merged.delta_max,
            header_y,
            controls_y,
            frames_y,
            frames_height,
            axis_y,
            status_y,
        });
    }
    let image_height = cursor_y.saturating_sub(lane_gap) + FOOTER_HEIGHT + 16;
    Ok((prepared, image_height))
}

fn write_multi_lane_section<W: Write>(
    writer: &mut W,
    options: &RenderOptions,
    item: &PreparedLane<'_>,
    lane_idx: usize,
    frames_width: usize,
    right_x: usize,
) -> io::Result<()> {
    let lane = item.lane;
    let lane_id = escape_xml(&lane.id);
    let lane_scope = escape_xml(&lane.scope);
    let lane_unit = escape_xml(&lane.unit);
    let lane_count = escape_xml(&lane.count_name);
    let lane_title = escape_xml(&lane.title);
    let total_txt = format_grouped_samples(item.total_time, options.factor);
    let palette = palette_for_lane(&lane.id);
    let frames_width_f64 = usize_as_f64(frames_width.max(1));
    let frames_height_f64 = usize_as_f64(item.frames_height);
    let icon = lane_icon_svg(
        &lane.id,
        usize_as_f64(XPAD),
        usize_as_f64(item.header_y - 14),
    );

    if lane_idx > 0 {
        let rule_y = item.header_y.saturating_sub(32);
        writeln!(
            writer,
            r#"<path class="rule-thick" d="M{XPAD} {rule_y}H{right_x}"/>"#
        )?;
    }

    let mut grid_buf = String::new();
    write_gridlines(&mut grid_buf, frames_width_f64, frames_height_f64);
    let mut axis_buf = String::new();
    write_axis_labels(
        &mut axis_buf,
        usize_as_f64(XPAD),
        usize_as_f64(item.axis_y),
        frames_width_f64,
    );

    let title_x = XPAD + 24;
    let total_x = title_x + lane.title.chars().count().saturating_mul(9) + 18;
    let reset_w = 112;
    let lane_unzoom_x = right_x.saturating_sub(reset_w);
    let lane_matched_x = lane_unzoom_x.saturating_sub(14);
    let reset_y = item.controls_y.saturating_sub(21);
    let reset_icon = reset_icon_svg(usize_as_f64(lane_unzoom_x + 12), usize_as_f64(reset_y + 8));
    writeln!(
        writer,
        r#"{icon}
<text class="lane-title" x="{title_x}" y="{header_y}">{lane_title}</text>
<text class="lane-total" x="{total_x}" y="{header_y}">{total_txt} {lane_count}</text>
<text id="matched-{lane_id}" class="lane-matched" x="{lane_matched_x}" y="{controls_y}" text-anchor="end"></text>
<g id="unzoom-{lane_id}" class="control-group control-disabled lane-unzoom" role="button" tabindex="0" aria-disabled="true" aria-label="Reset zoom for {lane_title}">
<rect class="control-box" x="{lane_unzoom_x}" y="{reset_y}" width="{reset_w}" height="30" rx="6" ry="6"/>
{reset_icon}
<text class="control" x="{reset_text_x}" y="{controls_y}">Reset lane</text>
</g>
<svg class="lane-frames" data-lane-id="{lane_id}" data-scope="{lane_scope}" data-unit="{lane_unit}" data-count-name="{lane_count}" x="{XPAD}" y="{frames_y}" width="{frames_width}" height="{frames_height}" total_samples="{timemax}">
{grid_buf}"#,
        header_y = item.header_y,
        controls_y = item.controls_y,
        reset_text_x = lane_unzoom_x + 32,
        frames_y = item.frames_y,
        frames_height = item.frames_height,
        timemax = item.total_time,
    )?;

    let params = FrameGroupParams {
        total_time: item.total_time,
        delta_max: item.delta_max,
        frames_height: item.frames_height,
        frames_width_f64,
        direction: Direction::Straight,
        count_name: &lane.count_name,
        palette,
        lane_id: Some(lane.id.as_str()),
    };
    write_frame_groups(writer, options, &item.kept, &params)?;

    let summary = default_status_summary(
        &item.kept,
        item.total_time,
        options.factor,
        &lane.count_name,
        Some(lane.id.as_str()),
    );
    writeln!(writer, "</svg>\n{axis_buf}")?;
    write_status_card(
        writer,
        item.status_y,
        frames_width,
        right_x,
        &format!("-{lane_id}"),
        &summary,
    )
}

/// Renders one or more independent flamegraph lanes stacked vertically in one
/// SVG document with per-lane scopes, units, zoom, and cross-lane search.
///
/// # Errors
///
/// Returns an `io::Error` when no lane contains valid stacks or writing fails.
pub fn render_multi_lane_flamegraph<W: Write>(
    options: &RenderOptions,
    lanes: &[FlamegraphLane],
    mut writer: W,
) -> io::Result<()> {
    validate_render_options(options)?;
    let image_width = options.image_width;
    let frames_width = image_width.saturating_sub(2 * XPAD);
    let right_x = image_width.saturating_sub(XPAD);
    let (prepared, image_height) = prepare_lanes(options, lanes)?;

    if prepared.is_empty() {
        write_error_svg(options, &mut writer)?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "No stack counts found",
        ));
    }

    let css = multi_lane_css(
        &options.font_type,
        options.font_size,
        &options.uicolor,
        &options.stroke_color,
    );
    let script_globals = format!(
        "var fontsize = {font_size};\nvar fontwidth = {font_width};\nvar xpad = {XPAD};\nvar searchcolor = \"{searchcolor}\";",
        font_size = options.font_size,
        font_width = options.font_width,
        searchcolor = escape_js_string(&options.search_color),
    );
    write_svg_document_header(
        &mut writer,
        &SvgDocumentHeader {
            image_width,
            image_height,
            title: &options.title,
            subtitle: options
                .subtitle
                .as_deref()
                .unwrap_or(DEFAULT_SUBTITLE_MULTI),
            css: &css,
            script_globals: &script_globals,
            viewer_js: MULTI_LANE_VIEWER_JS,
        },
    )?;

    write_toolbar(&mut writer, right_x, &format!("{} lanes", prepared.len()))?;
    writeln!(
        writer,
        r#"<text id="details" class="hide" x="{XPAD}" y="{details_y}"> </text>"#,
        details_y = image_height.saturating_sub(4),
    )?;

    for (lane_idx, item) in prepared.iter().enumerate() {
        write_multi_lane_section(&mut writer, options, item, lane_idx, frames_width, right_x)?;
    }
    write_footer(
        &mut writer,
        image_height.saturating_sub(18),
        right_x,
        "Each lane keeps its own unit, scale, and reset.",
    )?;
    writeln!(writer, "</svg>")
}

/// Renders folded stack text from a reader into an SVG flamegraph.
///
/// # Errors
///
/// Returns an `io::Error` when reading/writing fails or when no valid stack
/// counts are present (`ErrorKind::InvalidData`, after emitting an error SVG).
pub fn render_flamegraph_from_reader<R: Read, W: Write>(
    options: &RenderOptions,
    mut reader: R,
    writer: W,
) -> io::Result<()> {
    let mut input = String::new();
    reader.read_to_string(&mut input)?;
    render_flamegraph_from_str(options, &input, writer)
}

/// Renders folded stack text into an SVG flamegraph.
///
/// # Errors
///
/// Returns an `io::Error` when writing fails or when no valid stack counts are
/// present (`ErrorKind::InvalidData`, after emitting an error SVG).
pub fn render_flamegraph_from_str<W: Write>(
    options: &RenderOptions,
    input: &str,
    writer: W,
) -> io::Result<()> {
    render_flamegraph_from_lines(options, input.lines(), writer)
}

const MAX_IMAGE_WIDTH: usize = 1_000_000;
const MAX_FRAME_HEIGHT: usize = 10_000;
const MAX_FONT_SIZE: usize = 10_000;

fn validate_render_options(options: &RenderOptions) -> io::Result<()> {
    if !options.min_width.is_finite() || options.min_width < 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "min_width must be finite and non-negative",
        ));
    }
    if !options.font_width.is_finite() || options.font_width < 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "font_width must be finite and non-negative",
        ));
    }
    if !options.factor.is_finite() || options.factor < 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "factor must be finite and non-negative",
        ));
    }
    if options.font_size == 0 || options.font_size > MAX_FONT_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("font_size must be between 1 and {MAX_FONT_SIZE}"),
        ));
    }
    if options.frame_height == 0 || options.frame_height > MAX_FRAME_HEIGHT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame_height must be between 1 and {MAX_FRAME_HEIGHT}"),
        ));
    }
    let min_image_width = 2 * XPAD + 1;
    if options.image_width < min_image_width || options.image_width > MAX_IMAGE_WIDTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("image_width must be between {min_image_width} and {MAX_IMAGE_WIDTH}"),
        ));
    }
    Ok(())
}

/// Renders a minimal HTML wrapper that loads the sibling SVG file directly
/// via `<object type="image/svg+xml">` while preserving interactivity and
/// matching the Wave 1 light/dark page background.
#[must_use]
pub fn render_flamegraph_html(svg_filename: &str, title: &str) -> String {
    let escaped_title = escape_xml(title);
    let escaped_label = escape_xml(svg_filename);
    let mut href = String::with_capacity(svg_filename.len());
    for byte in svg_filename.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            href.push(char::from(byte));
        } else {
            let _ = write!(href, "%{byte:02X}");
        }
    }
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{escaped_title}</title>
<style>
:root {{ color-scheme: light dark; }}
body {{ margin: 0; padding: 16px; background: #fff; font: 14px/1.4 -apple-system, BlinkMacSystemFont, "Segoe UI", Arial, sans-serif; }}
main {{ max-width: 1248px; margin: 0 auto; }}
object {{ display: block; width: 100%; border: 0; }}
a {{ color: #085ac4; }}
@media (prefers-color-scheme: dark) {{
  body {{ background: #141c28; }}
  a {{ color: #8acaff; }}
}}
</style>
</head>
<body>
<main>
<object data="{href}" type="image/svg+xml" aria-label="{escaped_title}">
<a href="{href}">Open {escaped_label}</a>
</object>
</main>
</body>
</html>
"#
    )
}

/// Renders an iterator of folded stack lines into an SVG flamegraph.
///
/// # Errors
///
/// Returns an `io::Error` when options are invalid (`ErrorKind::InvalidInput`),
/// when writing fails, when frame/layout arithmetic overflows, or when no valid
/// stack counts are present (`ErrorKind::InvalidData`, after emitting an error SVG).
pub fn render_flamegraph_from_lines<'a, I, W>(
    options: &RenderOptions,
    lines: I,
    mut writer: W,
) -> io::Result<()>
where
    I: IntoIterator<Item = &'a str>,
    W: Write,
{
    validate_render_options(options)?;

    let mut cleaned = lines
        .into_iter()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("# "))
        .collect::<Vec<_>>();
    cleaned.sort_unstable();

    let merged = merge_frames(&cleaned, true)?;
    if merged.total_time == 0 {
        write_error_svg(options, &mut writer)?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "No stack counts found",
        ));
    }

    write_flamegraph_svg(options, &merged, &mut writer)
}

fn merge_frames<'a>(lines: &[&'a str], allow_diff: bool) -> io::Result<MergedStacks<'a>> {
    let mut frames = Vec::new();
    let mut last: Vec<&'a str> = Vec::new();
    let mut open: Vec<OpenFrame> = Vec::new();
    let mut this_stack: Vec<&'a str> = Vec::new();
    let mut time = 0_u64;
    let mut delta_max = 0_u128;

    for &line in lines {
        let Some((stack, nsamples, delta)) = parse_folded_line(line, allow_diff) else {
            continue;
        };
        if let Some(d) = delta {
            delta_max = delta_max.max(d.unsigned_abs());
        }

        this_stack.clear();
        this_stack.push("");
        this_stack.extend(stack.split(';'));

        let shared = last
            .iter()
            .zip(this_stack.iter())
            .take_while(|(left, right)| left == right)
            .count();

        for depth in shared..last.len() {
            let entry = &open[depth];
            frames.push(TimedFrame {
                function: last[depth],
                depth,
                start_time: entry.start_time,
                end_time: time,
                delta: entry.delta,
            });
        }
        open.truncate(shared);

        let leaf_depth = this_stack.len() - 1;
        if shared == this_stack.len() {
            if let Some(d) = delta {
                let entry = &mut open[leaf_depth];
                let combined =
                    entry.delta.unwrap_or(0).checked_add(d).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "delta overflow")
                    })?;
                entry.delta = Some(combined);
                delta_max = delta_max.max(combined.unsigned_abs());
            }
        } else {
            for depth in shared..this_stack.len() {
                let frame_delta = if depth == leaf_depth {
                    delta
                } else {
                    delta.map(|_| 0)
                };
                open.push(OpenFrame {
                    start_time: time,
                    delta: frame_delta,
                });
            }
        }

        last.clear();
        last.extend_from_slice(&this_stack);

        time = time.checked_add(nsamples).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "total sample count overflow")
        })?;
    }

    for depth in 0..last.len() {
        let entry = &open[depth];
        frames.push(TimedFrame {
            function: last[depth],
            depth,
            start_time: entry.start_time,
            end_time: time,
            delta: entry.delta,
        });
    }

    Ok(MergedStacks {
        frames,
        total_time: time,
        delta_max,
    })
}

fn parse_folded_line(line: &str, allow_diff: bool) -> Option<(&str, u64, Option<i128>)> {
    let (rest, last_tok) = rfind_samples(line)?;
    let samples = parse_nsamples(last_tok)?;
    let trimmed_rest = rest.trim_end();

    if allow_diff
        && let Some((prev_rest, prev_tok)) = rfind_samples(trimmed_rest)
        && let Some(original_samples) = parse_nsamples(prev_tok)
    {
        let stack = prev_rest.trim_end();
        if stack.is_empty() {
            return None;
        }
        let delta = i128::from(samples) - i128::from(original_samples);
        return Some((stack, samples, Some(delta)));
    }

    if trimmed_rest.is_empty() {
        return None;
    }
    Some((trimmed_rest, samples, None))
}

fn rfind_samples(line: &str) -> Option<(&str, &str)> {
    let (prefix, suffix) = line.rsplit_once(' ')?;
    if suffix.is_empty() {
        return None;
    }
    let mut seen_dot = false;
    let mut seen_digit = false;
    for byte in suffix.bytes() {
        if byte.is_ascii_digit() {
            seen_digit = true;
        } else if byte == b'.' && !seen_dot {
            seen_dot = true;
        } else {
            return None;
        }
    }
    seen_digit.then_some((prefix, suffix))
}

fn parse_nsamples(token: &str) -> Option<u64> {
    let int_part = token.split_once('.').map_or(token, |(int, _)| int);
    int_part.parse::<u64>().ok()
}

fn layout_overflow() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "SVG layout dimension overflow")
}

fn write_error_svg<W: Write>(options: &RenderOptions, writer: &mut W) -> io::Result<()> {
    let width = options.image_width;
    let font_size = options.font_size;
    let height = font_size.checked_mul(5).ok_or_else(layout_overflow)?;
    let title_y = font_size.checked_mul(2).ok_or_else(layout_overflow)?;
    let message_y = font_size.checked_mul(4).ok_or_else(layout_overflow)?;
    let font_type = escape_xml(&options.font_type);
    let uicolor = escape_xml(&options.uicolor);
    let title = escape_xml(&options.title);

    write!(
        writer,
        r#"<?xml version="1.0" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg version="1.1" width="{width}" height="{height}" viewBox="0 0 {width} {height}" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:fg="http://github.com/jonhoo/inferno">
<style type="text/css">svg{{--paper:#fff;--ink:#17293c}}@media (prefers-color-scheme: dark){{svg:not(.light){{--paper:#141c28;--ink:#edf2fa}}}}text{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Arial,{font_type};font-size:{font_size}px;fill:{uicolor}}}#title{{text-anchor:middle;font-size:17px;fill:var(--ink)}}.err{{fill:var(--ink)}}</style>
<rect width="{width}" height="{height}" fill="var(--paper)"/>
<text id="title" x="50%" y="{title_y}">{title}</text>
<text class="err" x="50%" y="{message_y}" text-anchor="middle">{ERROR_MESSAGE}</text>
</svg>
"#
    )
}

fn filter_and_sort_frames<'a>(
    frames: &[TimedFrame<'a>],
    total_time: u64,
    min_width: f64,
) -> (Vec<(TimedFrame<'a>, u64)>, usize) {
    let intervals: Vec<FrameInterval> = frames
        .iter()
        .map(|frame| FrameInterval {
            depth: frame.depth,
            start_time: frame.start_time,
            end_time: frame.end_time,
        })
        .collect();
    // Self weights are computed BEFORE min_width pruning so hidden children
    // never get falsely credited back to their parent.
    let self_weights = compute_self_weights(&intervals);
    let minwidth_time = min_width * count_as_f64(total_time) / 100.0;

    let mut kept = Vec::with_capacity(frames.len());
    let mut depthmax = 0_usize;
    for (frame, self_weight) in frames.iter().zip(self_weights) {
        let width = frame.end_time.saturating_sub(frame.start_time);
        if count_as_f64(width) >= minwidth_time {
            depthmax = depthmax.max(frame.depth);
            kept.push((
                TimedFrame {
                    function: frame.function,
                    depth: frame.depth,
                    start_time: frame.start_time,
                    end_time: frame.end_time,
                    delta: frame.delta,
                },
                self_weight,
            ));
        }
    }
    kept.sort_unstable_by_key(|(frame, _)| (frame.depth, frame.start_time));
    (kept, depthmax)
}

fn resolve_display_name<'a>(
    function: &'a str,
    is_root: bool,
    lane_id: Option<&str>,
    decoded: &'a mut String,
) -> &'a str {
    if is_root {
        return "all";
    }
    if let Some(id) = lane_id
        && (matches!(id, "tasks_busy" | "tasks_scheduled")
            || (id == "stitched_os_threads" && function.starts_with("[task] ")))
    {
        *decoded = crate::folded::task_frame_text(function);
        return decoded.as_str();
    }
    deannotate(function)
}

fn format_frame_title(
    title_buf: &mut String,
    escaped_name: &str,
    samples_txt: &str,
    count_name_escaped: &str,
    inc_pct: f64,
    delta: Option<i128>,
    timemax_f64: f64,
) {
    title_buf.clear();
    if let Some(signed) = delta {
        if signed == 0 {
            let _ = write!(
                title_buf,
                "{escaped_name} ({samples_txt} {count_name_escaped}, {inc_pct:.2}%; 0.00%)"
            );
        } else {
            let delta_pct = 100.0 * i128_as_f64(signed) / timemax_f64;
            let _ = write!(
                title_buf,
                "{escaped_name} ({samples_txt} {count_name_escaped}, {inc_pct:.2}%; {delta_pct:+.2}%)"
            );
        }
    } else {
        let _ = write!(
            title_buf,
            "{escaped_name} ({samples_txt} {count_name_escaped}, {inc_pct:.2}%)"
        );
    }
}

fn write_frame_groups<W: Write>(
    writer: &mut W,
    options: &RenderOptions,
    kept: &[(TimedFrame<'_>, u64)],
    params: &FrameGroupParams<'_>,
) -> io::Result<()> {
    let timemax_f64 = count_as_f64(params.total_time);
    let row_h = usize_as_f64(options.frame_height);
    let inset_y = RECT_INSET_Y.min(row_h * 0.1);
    let rect_height = (row_h - 2.0 * inset_y).max(0.5);
    let font_size_f64 = usize_as_f64(options.font_size);
    let baseline_offset = (row_h * 0.5 + font_size_f64 * 0.34).min(row_h - 2.0);
    let count_name_escaped = escape_xml(params.count_name);
    let mut prev_palette_by_depth: BTreeMap<usize, usize> = BTreeMap::new();
    let mut title_buf = String::new();
    let mut decoded_buf = String::new();

    for (idx, (frame, self_weight)) in kept.iter().enumerate() {
        let samples = frame.end_time.saturating_sub(frame.start_time);
        let left_px = count_as_f64(frame.start_time) * params.frames_width_f64 / timemax_f64;
        let width_px = count_as_f64(samples) * params.frames_width_f64 / timemax_f64;
        let (rect_x, rect_w, corner_radius) = rect_geometry(left_px, width_px);
        let row_y = match params.direction {
            Direction::Straight => usize_as_f64(
                params
                    .frames_height
                    .saturating_sub((frame.depth + 1) * options.frame_height),
            ),
            Direction::Inverted => usize_as_f64(frame.depth * options.frame_height),
        };
        let is_root = frame.function.is_empty() && frame.depth == 0;
        let display_name =
            resolve_display_name(frame.function, is_root, params.lane_id, &mut decoded_buf);
        let samples_txt = format_grouped_samples(samples, options.factor);
        let self_txt = format_grouped_samples(*self_weight, options.factor);
        let inc_pct = 100.0 * count_as_f64(samples) / timemax_f64;
        let self_pct = 100.0 * count_as_f64(*self_weight) / timemax_f64;
        if is_root {
            title_buf.clear();
            let _ = write!(title_buf, "all ({samples_txt} {count_name_escaped}, 100%)");
        } else {
            let signed_delta = frame
                .delta
                .map(|d| if options.negate_differentials { -d } else { d });
            format_frame_title(
                &mut title_buf,
                &escape_xml(display_name),
                &samples_txt,
                &count_name_escaped,
                inc_pct,
                signed_delta,
                timemax_f64,
            );
        }
        let aria_label = escape_xml(&format_aria_label(
            display_name,
            &samples_txt,
            inc_pct,
            &self_txt,
            self_pct,
            params.count_name,
        ));
        let (chosen_idx, fill) = frame_fill(
            frame.function,
            display_name,
            frame.delta,
            params.delta_max,
            options.negate_differentials,
            is_root,
            params.palette,
            prev_palette_by_depth.get(&frame.depth).copied(),
        );
        if let Some(chosen) = chosen_idx {
            prev_palette_by_depth.insert(frame.depth, chosen);
        }
        let class_attr = if is_root { r#" class="base""# } else { "" };
        let tabindex = if idx == 0 { "0" } else { "-1" };
        let (rect_y, text_y) = (row_y + inset_y, row_y + baseline_offset);
        write!(
            writer,
            r#"<g{class_attr} role="button" tabindex="{tabindex}" data-self="{self_weight}" aria-label="{aria_label}"><title>{title_buf}</title><rect x="{rect_x:.3}" y="{rect_y:.2}" width="{rect_w:.3}" height="{rect_height:.1}" rx="{corner_radius:.3}" fill="{fill}" fg:x="{start}" fg:w="{samples}"/>"#,
            start = frame.start_time,
        )?;
        write_frame_label(
            writer,
            display_name,
            left_px,
            width_px,
            text_y,
            inc_pct,
            font_size_f64,
            options.font_width,
        )?;
        writeln!(writer, "</g>")?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_frame_label<W: Write>(
    writer: &mut W,
    display_name: &str,
    left_px: f64,
    width_px: f64,
    text_y: f64,
    inc_pct: f64,
    font_size_f64: f64,
    font_width: f64,
) -> io::Result<()> {
    if let Some(label) = truncate_label(display_name, width_px - 14.0, font_size_f64, font_width) {
        write!(
            writer,
            r#"<text x="{:.3}" y="{text_y:.1}">{}</text>"#,
            left_px + 7.0,
            escape_xml(&label),
        )?;
        if should_show_percent(width_px, &label, font_size_f64, font_width) {
            write!(
                writer,
                r#"<text class="pc" x="{:.3}" y="{text_y:.1}" text-anchor="end">{inc_pct:.2}%</text>"#,
                left_px + width_px - 8.0,
            )?;
        }
    }
    Ok(())
}

fn write_flamegraph_svg<W: Write>(
    options: &RenderOptions,
    merged: &MergedStacks<'_>,
    writer: &mut W,
) -> io::Result<()> {
    let timemax = merged.total_time;
    let (kept, depthmax) = filter_and_sort_frames(&merged.frames, timemax, options.min_width);
    let image_width = options.image_width;
    let frames_width = image_width.saturating_sub(2 * XPAD);
    let frames_width_f64 = usize_as_f64(frames_width.max(1));
    let right_x = image_width.saturating_sub(XPAD);
    let frames_height = depthmax
        .checked_add(1)
        .and_then(|levels| levels.checked_mul(options.frame_height))
        .ok_or_else(layout_overflow)?;
    let frames_y = TOOLBAR_Y + TOOLBAR_HEIGHT + FRAMES_TOP_PAD;
    let axis_y = frames_y + frames_height + 16;
    let status_y = axis_y + 12;
    let footer_y = status_y + STATUS_BAR_HEIGHT + 24;
    let image_height = footer_y + 16;

    let css = single_lane_css(
        &options.font_type,
        options.font_size,
        &options.uicolor,
        &options.stroke_color,
    );
    let script_globals = format!(
        "var nametype = \"{nametype}\";\nvar fontsize = {font_size};\nvar fontwidth = {font_width};\nvar xpad = {XPAD};\nvar inverted = {inverted};\nvar searchcolor = \"{searchcolor}\";\nvar countname = \"{countname}\";\nvar frameareawidth = {frames_width};",
        nametype = escape_js_string(&options.name_type),
        font_size = options.font_size,
        font_width = options.font_width,
        inverted = matches!(options.direction, Direction::Inverted),
        searchcolor = escape_js_string(&options.search_color),
        countname = escape_js_string(&options.count_name),
    );
    let total_txt = format_grouped_samples(timemax, options.factor);
    let default_sub = format!("{total_txt} {}", options.count_name);
    write_svg_document_header(
        writer,
        &SvgDocumentHeader {
            image_width,
            image_height,
            title: &options.title,
            subtitle: options.subtitle.as_deref().unwrap_or(&default_sub),
            css: &css,
            script_globals: &script_globals,
            viewer_js: SINGLE_LANE_VIEWER_JS,
        },
    )?;

    write_toolbar(writer, right_x, &format!("{} frames", kept.len()))?;
    let mut grid_buf = String::new();
    write_gridlines(&mut grid_buf, frames_width_f64, usize_as_f64(frames_height));
    let mut axis_buf = String::new();
    write_axis_labels(
        &mut axis_buf,
        usize_as_f64(XPAD),
        usize_as_f64(axis_y),
        frames_width_f64,
    );

    writeln!(
        writer,
        r#"<svg id="frames" x="{XPAD}" y="{frames_y}" width="{frames_width}" height="{frames_height}" total_samples="{timemax}">
{grid_buf}"#
    )?;
    let params = FrameGroupParams {
        total_time: timemax,
        delta_max: merged.delta_max,
        frames_height,
        frames_width_f64,
        direction: options.direction,
        count_name: &options.count_name,
        palette: FramePalette::Warm,
        lane_id: None,
    };
    write_frame_groups(writer, options, &kept, &params)?;

    writeln!(writer, "</svg>\n{axis_buf}")?;
    let summary = default_status_summary(&kept, timemax, options.factor, &options.count_name, None);
    write_status_card(writer, status_y, frames_width, right_x, "", &summary)?;
    let note = format!(
        "Frame width shows inclusive weight. Percentages use all {total_txt} {}.",
        options.count_name
    );
    write_footer(writer, footer_y, right_x, &note)?;
    writeln!(writer, "</svg>")
}

fn format_grouped_samples(samples: u64, factor: f64) -> String {
    if (factor - 1.0).abs() < f64::EPSILON {
        return format_grouped_u128(u128::from(samples));
    }
    let scaled = (count_as_f64(samples) * factor).round();
    if !scaled.is_finite() || scaled <= 0.0 {
        return "0".to_owned();
    }
    // 2^128 is exact in f64; format larger scaled values explicitly rather than
    // silently saturating `as u128` to u128::MAX.
    if scaled >= 2.0_f64.powi(128) {
        return format!("{scaled:.3e}");
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rounded = scaled as u128;
    format_grouped_u128(rounded)
}

fn format_grouped_u128(value: u128) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut grouped = String::with_capacity(len + (len - 1) / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (len - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    grouped
}

fn count_as_f64(value: u64) -> f64 {
    let high = u32::try_from(value >> 32).expect("upper 32 bits");
    let low = u32::try_from(value & u64::from(u32::MAX)).expect("lower 32 bits");
    f64::from(high).mul_add(4_294_967_296.0, f64::from(low))
}

fn usize_as_f64(value: usize) -> f64 {
    count_as_f64(u64::try_from(value).expect("usize fits in u64"))
}

fn u128_as_f64(value: u128) -> f64 {
    const TWO_POW_64: f64 = 4_294_967_296.0 * 4_294_967_296.0;
    let high = u64::try_from(value >> 64).expect("upper 64 bits");
    let low = u64::try_from(value & u128::from(u64::MAX)).expect("lower 64 bits");
    count_as_f64(high).mul_add(TWO_POW_64, count_as_f64(low))
}

fn i128_as_f64(value: i128) -> f64 {
    let mag = u128_as_f64(value.unsigned_abs());
    if value < 0 { -mag } else { mag }
}

#[cfg(test)]
mod tests {
    use super::{
        Direction, RenderOptions, color_scale, deannotate, format_grouped_u128,
        render_flamegraph_from_lines, render_flamegraph_from_str,
    };
    use crate::flamegraph::analysis::parse_flamegraph;

    #[test]
    fn round_trips_straight_and_inverted_matching_inferno_accounting() {
        let stacks = "app;work;work;<T as Trait>::get 40\napp;work;rustls::encrypt 30\napp;__arm64_sys_read 20\napp 10\n";

        for direction in [Direction::Straight, Direction::Inverted] {
            let options = RenderOptions {
                direction,
                factor: 2.0,
                count_name: "bytes".to_owned(),
                title: "Custom <Title> & Co".to_owned(),
                subtitle: Some("Sub <title>".to_owned()),
                ..RenderOptions::default()
            };
            let mut native_svg = Vec::new();
            render_flamegraph_from_str(&options, stacks, &mut native_svg).expect("native svg");
            let native_text = String::from_utf8(native_svg).expect("utf-8");

            let mut inferno_opts = inferno::flamegraph::Options::default();
            inferno_opts.direction = match direction {
                Direction::Straight => inferno::flamegraph::Direction::Straight,
                Direction::Inverted => inferno::flamegraph::Direction::Inverted,
            };
            inferno_opts.factor = 2.0;
            inferno_opts.count_name = "bytes".to_owned();
            let mut inferno_svg = Vec::new();
            inferno::flamegraph::from_lines(&mut inferno_opts, stacks.lines(), &mut inferno_svg)
                .expect("inferno svg");
            let inferno_text = String::from_utf8(inferno_svg).expect("utf-8");

            let native_profile = parse_flamegraph(&native_text).expect("parse native");
            let inferno_profile = parse_flamegraph(&inferno_text).expect("parse inferno");
            assert_eq!(native_profile, inferno_profile);
            assert!(native_text.contains("bytes"));
            assert!(native_text.contains("Custom &lt;Title&gt; &amp; Co"));
            assert!(native_text.contains("Sub &lt;title&gt;"));
        }
    }

    #[test]
    fn renders_multi_lane_svg_with_independent_scopes_and_units() {
        let lanes = vec![
            super::FlamegraphLane {
                id: "os_threads".to_owned(),
                title: "OS Worker Threads".to_owned(),
                scope: "os_threads".to_owned(),
                unit: "microseconds".to_owned(),
                count_name: "us".to_owned(),
                folded_stacks: "tokio-rt-worker;park_timeout 800\ntokio-rt-worker;epoll_wait 200\n"
                    .to_owned(),
            },
            super::FlamegraphLane {
                id: "tasks_busy".to_owned(),
                title: "Tokio Tasks (Busy)".to_owned(),
                scope: "tasks_busy".to_owned(),
                unit: "nanoseconds".to_owned(),
                count_name: "ns".to_owned(),
                folded_stacks: "tokio;completed;src/main.rs:42;db_query 5000000\n".to_owned(),
            },
        ];
        let mut svg = Vec::new();
        super::render_multi_lane_flamegraph(
            &RenderOptions {
                title: "Dual Profile".to_owned(),
                factor: 2.0,
                ..RenderOptions::default()
            },
            &lanes,
            &mut svg,
        )
        .expect("multi-lane svg");
        let text = String::from_utf8(svg).expect("utf-8");
        assert!(text.contains(r#"data-lane-id="os_threads""#));
        assert!(text.contains(r#"data-lane-id="tasks_busy""#));
        assert!(text.contains("total_samples=\"1000\""));
        assert!(text.contains("total_samples=\"5000000\""));
        assert!(text.contains("OS Worker Threads</text>"));
        assert!(text.contains(r#"data-scope="os_threads""#));
        assert!(text.contains(r#"data-unit="microseconds""#));
        assert!(text.contains("Tokio Tasks (Busy)</text>"));
        assert!(text.contains(r#"data-scope="tasks_busy""#));
        assert!(text.contains(r#"data-unit="nanoseconds""#));
        assert!(text.contains("2,000 us</text>"));
        assert!(text.contains("10,000,000 ns</text>"));
        assert!(text.contains("all (2,000 us, 100%)"));
        assert!(!text.contains("+ 2 * xpad"));
        assert!(text.contains("all (10,000,000 ns, 100%)"));
    }

    #[test]
    fn renders_differential_stacks_with_colors_and_analysis_parity() {
        let lines = ["app;work 50 70", "app;read 50 30", "app;same 10 10"];
        let mut svg = Vec::new();
        render_flamegraph_from_lines(&RenderOptions::default(), lines, &mut svg)
            .expect("differential svg");
        let svg_text = String::from_utf8(svg).expect("utf-8");

        let profile = parse_flamegraph(&svg_text).expect("parse differential");
        assert_eq!(profile.total_samples, 110);
        assert!(svg_text.contains("; +18.18%)"), "{svg_text}");
        assert!(svg_text.contains("; -18.18%)"), "{svg_text}");
        assert!(svg_text.contains("; 0.00%)"), "{svg_text}");
        assert!(svg_text.contains("fill=\"rgb(255,100,100)\""), "{svg_text}");
        assert!(svg_text.contains("fill=\"rgb(100,100,255)\""), "{svg_text}");
        assert!(svg_text.contains("fill=\"rgb(250,250,250)\""), "{svg_text}");

        // Negating differentials flips signs and red/blue channels.
        let negated_options = RenderOptions {
            negate_differentials: true,
            ..RenderOptions::default()
        };
        let mut negated_svg = Vec::new();
        render_flamegraph_from_lines(&negated_options, lines, &mut negated_svg)
            .expect("negated differential svg");
        let negated_text = String::from_utf8(negated_svg).expect("utf-8");
        assert!(negated_text.contains("work (70 samples, 63.64%; -18.18%)"));
        assert!(negated_text.contains("read (30 samples, 27.27%; +18.18%)"));
    }

    #[test]
    fn prunes_frames_below_min_width_and_handles_fractional_counts() {
        let options = RenderOptions {
            min_width: 2.0,
            ..RenderOptions::default()
        };
        let mut svg = Vec::new();
        render_flamegraph_from_lines(
            &options,
            ["# comment line", "", "app;tiny 1.9", "app;work 9999.1"],
            &mut svg,
        )
        .expect("svg");
        let svg_text = String::from_utf8(svg).expect("utf-8");
        let profile = parse_flamegraph(&svg_text).expect("profile");
        assert_eq!(profile.total_samples, 10_000);
        assert!(!profile.inclusive.iter().any(|entry| entry.name == "tiny"));
        assert_eq!(
            profile
                .self_samples
                .iter()
                .find(|entry| entry.name == "app")
                .expect("app")
                .samples,
            1
        );
        assert!(svg_text.contains("10,000 samples"));
    }

    #[test]
    fn empty_or_invalid_input_emits_error_svg_and_returns_invalid_data() {
        for input in ["", "   \n# comment only\n", "no_count_here\n"] {
            let mut svg = Vec::new();
            let err = render_flamegraph_from_str(&RenderOptions::default(), input, &mut svg)
                .expect_err("must fail on zero samples");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            let svg_text = String::from_utf8(svg).expect("utf-8");
            assert!(svg_text.contains("ERROR: No valid input provided to flamegraph"));
            assert!(svg_text.contains("height=\"60\""));
        }
    }

    #[test]
    fn deannotates_and_formats_grouped_counts_and_is_deterministic() {
        assert_eq!(deannotate("sys_read_[k]"), "sys_read");
        assert_eq!(deannotate("inlined_[i]"), "inlined");
        assert_eq!(deannotate("jit_[j]"), "jit");
        assert_eq!(deannotate("wake_[w]"), "wake");
        assert_eq!(deannotate("plain"), "plain");
        assert_eq!(format_grouped_u128(999), "999");
        assert_eq!(format_grouped_u128(1_000), "1,000");
        assert_eq!(format_grouped_u128(1_234_567), "1,234,567");
        assert_eq!(color_scale(0, 10), (250, 250, 250));
        assert_eq!(color_scale(10, 10), (255, 100, 100));
        assert_eq!(color_scale(-10, 10), (100, 100, 255));

        let stacks = "app;sys_read_[k] 12345\napp;work_[i] 67890\napp;-- 1000\napp;- 1000\n";
        let mut first = Vec::new();
        let mut second = Vec::new();
        render_flamegraph_from_str(&RenderOptions::default(), stacks, &mut first).expect("first");
        render_flamegraph_from_str(&RenderOptions::default(), stacks, &mut second).expect("second");
        assert_eq!(first, second);
        let text = String::from_utf8(first).expect("utf-8");
        assert!(text.contains("sys_read (12,345 samples"));
        assert!(text.contains("work (67,890 samples"));
        assert!(text.contains("fill=\"rgb(160,160,160)\""));
        assert!(text.contains("fill=\"rgb(200,200,200)\""));
    }

    #[test]
    fn truncates_long_labels_and_escapes_xml_special_characters() {
        let long_name = "very_long_function_name_<T>&\"'more_characters_here";
        let stacks = format!("app;{long_name} 5\napp;other 95\n");
        let mut svg = Vec::new();
        render_flamegraph_from_str(&RenderOptions::default(), &stacks, &mut svg).expect("svg");
        let text = String::from_utf8(svg).expect("utf-8");
        let doc = roxmltree::Document::parse_with_options(
            &text,
            roxmltree::ParsingOptions {
                allow_dtd: true,
                ..roxmltree::ParsingOptions::default()
            },
        )
        .expect("valid XML 1.0 SVG");
        assert_eq!(doc.root_element().tag_name().name(), "svg");
        let profile = parse_flamegraph(&text).expect("parse");
        assert!(
            profile
                .inclusive
                .iter()
                .any(|entry| entry.name == long_name)
        );
        // 5% of 1152px = 57.6px (43.6px after 14px padding) -> truncated with single ellipsis.
        assert!(text.contains("very_\u{2026}</text>"), "{text}");
        assert!(!text.contains("very_l..</text>"), "{text}");
    }

    #[test]
    fn merges_duplicate_and_unsorted_stacks_and_validates_cdata_escaping() {
        let options = RenderOptions {
            name_type: "Fn ]]> \"test\":".to_owned(),
            search_color: "#e600e6".to_owned(),
            stroke_color: "#222222".to_owned(),
            ..RenderOptions::default()
        };
        let stacks = "app;work 30\napp;read 20\napp;work 50\n";
        let mut svg = Vec::new();
        render_flamegraph_from_str(&options, stacks, &mut svg).expect("svg");
        let text = String::from_utf8(svg).expect("utf-8");
        let doc = roxmltree::Document::parse_with_options(
            &text,
            roxmltree::ParsingOptions {
                allow_dtd: true,
                ..roxmltree::ParsingOptions::default()
            },
        )
        .expect("valid XML 1.0 SVG");
        assert_eq!(doc.root_element().tag_name().name(), "svg");
        let profile = parse_flamegraph(&text).expect("parse");
        assert_eq!(profile.total_samples, 100);
        assert_eq!(
            profile
                .self_samples
                .iter()
                .find(|entry| entry.name == "work")
                .expect("work")
                .samples,
            80
        );
        assert!(text.contains("#frames rect, .lane-frames rect { stroke:#222222; }"));
    }

    #[test]
    fn validates_render_options_and_handles_huge_scaled_samples() {
        let base = RenderOptions::default();
        for bad in [
            RenderOptions {
                min_width: f64::NAN,
                ..base.clone()
            },
            RenderOptions {
                min_width: -0.1,
                ..base.clone()
            },
            RenderOptions {
                font_width: f64::INFINITY,
                ..base.clone()
            },
            RenderOptions {
                factor: -1.0,
                ..base.clone()
            },
            RenderOptions {
                font_size: 0,
                ..base.clone()
            },
            RenderOptions {
                font_size: usize::MAX,
                ..base.clone()
            },
            RenderOptions {
                frame_height: 0,
                ..base.clone()
            },
            RenderOptions {
                image_width: 20,
                ..base.clone()
            },
            RenderOptions {
                image_width: usize::MAX,
                ..base
            },
        ] {
            let mut svg = Vec::new();
            let err = render_flamegraph_from_str(&bad, "app 1\n", &mut svg)
                .expect_err("invalid options must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }

        let formatted = super::format_grouped_samples(1, 1e40);
        assert!(
            formatted.contains('e'),
            "expected scientific format, got {formatted}"
        );
    }

    #[test]
    fn merges_consecutive_duplicate_differential_stacks_and_updates_delta_max() {
        let lines = ["app;work 10 20", "app;work 5 25", "app;other 20 20"];
        let mut svg = Vec::new();
        render_flamegraph_from_lines(&RenderOptions::default(), lines, &mut svg)
            .expect("differential svg");
        let text = String::from_utf8(svg).expect("utf-8");
        // Total = 65; combined delta for work is +10 + +20 = +30 (+46.15%).
        assert!(
            text.contains("work (45 samples, 69.23%; +46.15%)"),
            "{text}"
        );
        // Because delta_max includes combined delta (+30), work gets full red saturation.
        assert!(text.contains("fill=\"rgb(255,100,100)\""), "{text}");
    }

    #[test]
    fn escapes_xml_control_chars_js_line_terminators_and_aligns_frame_width_math() {
        let options = RenderOptions {
            title: "T\u{0001}\u{0008}\u{000b}itle".to_owned(),
            name_type: "Fn\u{2028}\u{2029}\u{0007}:".to_owned(),
            ..RenderOptions::default()
        };
        let stacks = "app;bad\u{0002}\u{000c}name 100\n";
        let mut svg = Vec::new();
        render_flamegraph_from_str(&options, stacks, &mut svg).expect("svg");
        let text = String::from_utf8(svg).expect("utf-8");
        let doc = roxmltree::Document::parse_with_options(
            &text,
            roxmltree::ParsingOptions {
                allow_dtd: true,
                ..roxmltree::ParsingOptions::default()
            },
        )
        .expect("valid XML 1.0 SVG");
        assert_eq!(doc.root_element().tag_name().name(), "svg");
        assert!(text.contains("\\u2028\\u2029\\u0007"), "{text}");
        assert!(text.contains("frameareawidth = 1152;"), "{text}");
        assert!(text.contains(r#"width="1152""#), "{text}");
    }
}
