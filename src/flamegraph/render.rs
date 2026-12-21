use std::fmt::Write as _;
use std::io::{self, Read, Write};

const DEFAULT_IMAGE_WIDTH: usize = 1200;
const DEFAULT_FRAME_HEIGHT: usize = 16;
const DEFAULT_FONT_SIZE: usize = 12;
const DEFAULT_FONT_WIDTH: f64 = 0.59;
const DEFAULT_MIN_WIDTH: f64 = 0.01;
const XPAD: usize = 10;
const FRAMEPAD: usize = 1;

const BACKGROUND_TOP: &str = "#eeeeee";
const BACKGROUND_BOTTOM: &str = "#eeeeb0";

const ERROR_MESSAGE: &str = "ERROR: No valid input provided to flamegraph";

const VIEWER_JS: &str = r#"
"use strict";
var rootSvg, framesSvg, detailsEl, unzoomEl, searchEl, matchedEl;
var currentSearch = null;
var isSearching = false;

function init(evt) {
    rootSvg = document.documentElement;
    framesSvg = document.getElementById("frames");
    detailsEl = document.getElementById("details");
    unzoomEl = document.getElementById("unzoom");
    searchEl = document.getElementById("search");
    matchedEl = document.getElementById("matched");

    if (framesSvg) {
        var groups = framesSvg.children;
        for (var i = 0; i < groups.length; i++) {
            var g = groups[i];
            var rect = g.getElementsByTagName("rect")[0];
            var text = g.getElementsByTagName("text")[0];
            var title = g.getElementsByTagName("title")[0];
            if (!rect) continue;
            g.setAttribute("data-orig-x", rect.getAttribute("x") || "0%");
            g.setAttribute("data-orig-w", rect.getAttribute("width") || "0%");
            g.setAttribute("data-orig-fill", rect.getAttribute("fill") || "");
            if (text) {
                g.setAttribute("data-orig-tx", text.getAttribute("x") || "0%");
                g.setAttribute("data-orig-text", text.textContent || "");
            }
            if (title) {
                g.setAttribute("data-title", title.textContent || "");
            }
            g.addEventListener("mouseover", onFrameOver);
            g.addEventListener("mouseout", onFrameOut);
            g.addEventListener("click", onFrameClick);
        }
    }
    if (unzoomEl) {
        unzoomEl.addEventListener("click", resetZoom);
    }
    if (searchEl) {
        searchEl.addEventListener("click", toggleSearch);
    }
    window.addEventListener("keydown", function(e) {
        if (e.key === "/" || (e.key === "f" && (e.ctrlKey || e.metaKey))) {
            e.preventDefault();
            promptSearch();
        } else if (e.key === "Escape") {
            if (isSearching) {
                clearSearch();
            } else {
                resetZoom();
            }
        }
    });
}

function frameTitle(g) {
    return g.getAttribute("data-title") || "";
}

function frameName(g) {
    var title = frameTitle(g);
    var idx = title.lastIndexOf(" (");
    return idx >= 0 ? title.slice(0, idx) : title;
}

function onFrameOver(evt) {
    var g = evt.currentTarget;
    if (detailsEl) {
        detailsEl.textContent = nametype + " " + frameTitle(g);
    }
}

function onFrameOut() {
    if (detailsEl) {
        detailsEl.textContent = " ";
    }
}

function updateLabel(g, widthPct) {
    var text = g.getElementsByTagName("text")[0];
    if (!text) return;
    var name = frameName(g);
    if (name === "all") {
        text.textContent = "";
        return;
    }
    var frameAreaWidth = framesSvg ? parseFloat(framesSvg.getAttribute("width")) : 1180;
    if (!isFinite(frameAreaWidth) || frameAreaWidth <= 0) return;
    var charWidthPct = 100.0 * fontsize * fontwidth / frameAreaWidth;
    var fit = Math.floor(widthPct / charWidthPct);
    if (fit < 3) {
        text.textContent = "";
    } else if (name.length <= fit) {
        text.textContent = name;
    } else {
        text.textContent = name.slice(0, fit - 2) + "..";
    }
}

function onFrameClick(evt) {
    var target = evt.currentTarget;
    var rect = target.getElementsByTagName("rect")[0];
    if (!rect || !framesSvg) return;
    var zStart = parseFloat(rect.getAttribute("fg:x"));
    var zWidth = parseFloat(rect.getAttribute("fg:w"));
    var zY = parseFloat(rect.getAttribute("y"));
    if (!isFinite(zStart) || !isFinite(zWidth) || zWidth <= 0) return;
    var zEnd = zStart + zWidth;

    var total = parseFloat(framesSvg.getAttribute("total_samples"));
    if (zStart === 0 && zWidth === total) {
        resetZoom();
        return;
    }

    var frameAreaWidth = parseFloat(framesSvg.getAttribute("width"));
    if (!isFinite(frameAreaWidth) || frameAreaWidth <= 0) return;
    var textOffsetPct = 100.0 * 3.0 / frameAreaWidth;
    var groups = framesSvg.children;
    for (var i = 0; i < groups.length; i++) {
        var g = groups[i];
        var r = g.getElementsByTagName("rect")[0];
        var t = g.getElementsByTagName("text")[0];
        if (!r) continue;
        var x = parseFloat(r.getAttribute("fg:x"));
        var w = parseFloat(r.getAttribute("fg:w"));
        var y = parseFloat(r.getAttribute("y"));
        var end = x + w;

        g.classList.remove("hide", "parent");
        var isAncestor = inverted ? (y < zY) : (y > zY);
        if (isAncestor && x <= zStart && end >= zEnd) {
            g.classList.add("parent");
            r.setAttribute("x", "0.0000%");
            r.setAttribute("width", "100.0000%");
            if (t) t.setAttribute("x", textOffsetPct.toFixed(4) + "%");
            updateLabel(g, 100.0);
        } else if (!isAncestor && end > zStart && x < zEnd) {
            var nx1 = Math.max(0.0, (x - zStart) / zWidth * 100.0);
            var nx2 = Math.min(100.0, (end - zStart) / zWidth * 100.0);
            var nw = Math.max(0.0, nx2 - nx1);
            r.setAttribute("x", nx1.toFixed(4) + "%");
            r.setAttribute("width", nw.toFixed(4) + "%");
            if (t) t.setAttribute("x", (nx1 + textOffsetPct).toFixed(4) + "%");
            updateLabel(g, nw);
        } else {
            g.classList.add("hide");
        }
    }
    if (unzoomEl) unzoomEl.classList.remove("hide");
    if (isSearching) applySearch(currentSearch);
}

function resetZoom() {
    if (!framesSvg) return;
    var groups = framesSvg.children;
    for (var i = 0; i < groups.length; i++) {
        var g = groups[i];
        var r = g.getElementsByTagName("rect")[0];
        var t = g.getElementsByTagName("text")[0];
        if (!r) continue;
        g.classList.remove("hide", "parent");
        r.setAttribute("x", g.getAttribute("data-orig-x"));
        r.setAttribute("width", g.getAttribute("data-orig-w"));
        if (t) {
            t.setAttribute("x", g.getAttribute("data-orig-tx"));
            t.textContent = g.getAttribute("data-orig-text");
        }
    }
    if (unzoomEl) unzoomEl.classList.add("hide");
    if (isSearching) applySearch(currentSearch);
}

function toggleSearch() {
    if (isSearching) {
        clearSearch();
    } else {
        promptSearch();
    }
}

function promptSearch() {
    var term = prompt("Enter a search term (regexp allowed, e.g. ^ext4_)", currentSearch || "");
    if (term === null || term === "") {
        clearSearch();
        return;
    }
    applySearch(term);
}

function clearSearch() {
    isSearching = false;
    currentSearch = null;
    if (framesSvg) {
        var groups = framesSvg.children;
        for (var i = 0; i < groups.length; i++) {
            var g = groups[i];
            var r = g.getElementsByTagName("rect")[0];
            if (r) r.setAttribute("fill", g.getAttribute("data-orig-fill"));
        }
    }
    if (searchEl) {
        searchEl.textContent = "Search";
        searchEl.classList.remove("show");
    }
    if (matchedEl) matchedEl.textContent = "";
}

function applySearch(term) {
    if (!framesSvg) return;
    var re;
    try {
        re = new RegExp(term, "i");
    } catch (e) {
        return;
    }
    isSearching = true;
    currentSearch = term;
    var intervals = [];
    var groups = framesSvg.children;
    for (var i = 0; i < groups.length; i++) {
        var g = groups[i];
        var r = g.getElementsByTagName("rect")[0];
        if (!r) continue;
        var origFill = g.getAttribute("data-orig-fill");
        var name = frameName(g);
        if (!g.classList.contains("hide") && name !== "all" && re.test(name)) {
            r.setAttribute("fill", searchcolor);
            var sx = parseFloat(r.getAttribute("x"));
            var sw = parseFloat(r.getAttribute("width"));
            if (isFinite(sx) && isFinite(sw) && sw > 0) {
                intervals.push([sx, sx + sw]);
            }
        } else {
            r.setAttribute("fill", origFill);
        }
    }
    intervals.sort(function(a, b) { return a[0] - b[0]; });
    var covered = 0.0;
    var prevEnd = -1.0;
    for (var j = 0; j < intervals.length; j++) {
        var start = Math.max(intervals[j][0], prevEnd);
        if (intervals[j][1] > start) {
            covered += intervals[j][1] - start;
            prevEnd = intervals[j][1];
        }
    }
    if (searchEl) {
        searchEl.textContent = "Reset Search";
        searchEl.classList.add("show");
    }
    if (matchedEl) {
        matchedEl.textContent = "Matched: " + covered.toFixed(1) + "%";
    }
}
"#;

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

const MULTI_LANE_VIEWER_JS: &str = r#"
"use strict";
var detailsEl, searchEl, matchedEl;
var lanes = [];
var currentSearch = null;
var isSearching = false;

function init(evt) {
    detailsEl = document.getElementById("details");
    searchEl = document.getElementById("search");
    matchedEl = document.getElementById("matched");
    var els = document.getElementsByClassName("lane-frames");
    for (var l = 0; l < els.length; l++) {
        var laneEl = els[l];
        var laneId = laneEl.getAttribute("data-lane-id") || ("lane-" + l);
        var unzoomEl = document.getElementById("unzoom-" + laneId);
        var lane = {
            id: laneId,
            el: laneEl,
            scope: laneEl.getAttribute("data-scope") || laneId,
            countName: laneEl.getAttribute("data-count-name") || "samples",
            unzoomEl: unzoomEl,
            groups: []
        };
        var children = laneEl.children;
        for (var i = 0; i < children.length; i++) {
            var g = children[i];
            var rect = g.getElementsByTagName("rect")[0];
            var text = g.getElementsByTagName("text")[0];
            var title = g.getElementsByTagName("title")[0];
            if (!rect) continue;
            g.setAttribute("data-orig-x", rect.getAttribute("x") || "0%");
            g.setAttribute("data-orig-w", rect.getAttribute("width") || "0%");
            g.setAttribute("data-orig-fill", rect.getAttribute("fill") || "");
            if (text) {
                g.setAttribute("data-orig-tx", text.getAttribute("x") || "0%");
                g.setAttribute("data-orig-text", text.textContent || "");
            }
            if (title) g.setAttribute("data-title", title.textContent || "");
            (function(activeLane) {
                g.addEventListener("mouseover", function(e) { onFrameOver(activeLane, e.currentTarget); });
                g.addEventListener("mouseout", onFrameOut);
                g.addEventListener("click", function(e) { onFrameClick(activeLane, e.currentTarget); });
            })(lane);
            lane.groups.push(g);
        }
        if (unzoomEl) {
            (function(activeLane) {
                unzoomEl.addEventListener("click", function() { resetLaneZoom(activeLane); });
            })(lane);
        }
        lanes.push(lane);
    }
    if (searchEl) searchEl.addEventListener("click", toggleSearch);
    window.addEventListener("keydown", function(e) {
        if (e.key === "/" || (e.key === "f" && (e.ctrlKey || e.metaKey))) {
            e.preventDefault();
            promptSearch();
        } else if (e.key === "Escape") {
            if (isSearching) {
                clearSearch();
            } else {
                for (var k = 0; k < lanes.length; k++) resetLaneZoom(lanes[k]);
            }
        }
    });
}

function frameTitle(g) { return g.getAttribute("data-title") || ""; }
function frameName(g) {
    var title = frameTitle(g);
    var idx = title.lastIndexOf(" (");
    return idx >= 0 ? title.slice(0, idx) : title;
}

function onFrameOver(lane, g) {
    if (detailsEl) detailsEl.textContent = "[" + lane.scope + "] " + frameTitle(g);
}
function onFrameOut() {
    if (detailsEl) detailsEl.textContent = " ";
}

function updateLabel(lane, g, widthPct) {
    var text = g.getElementsByTagName("text")[0];
    if (!text) return;
    var name = frameName(g);
    if (name === "all") { text.textContent = ""; return; }
    var frameAreaWidth = parseFloat(lane.el.getAttribute("width")) || 1180;
    var charWidthPct = 100.0 * fontsize * fontwidth / frameAreaWidth;
    var fit = Math.floor(widthPct / charWidthPct);
    if (fit < 3) text.textContent = "";
    else if (name.length <= fit) text.textContent = name;
    else text.textContent = name.slice(0, fit - 2) + "..";
}

function onFrameClick(lane, target) {
    var rect = target.getElementsByTagName("rect")[0];
    if (!rect) return;
    var zStart = parseFloat(rect.getAttribute("fg:x"));
    var zWidth = parseFloat(rect.getAttribute("fg:w"));
    var zY = parseFloat(rect.getAttribute("y"));
    if (!isFinite(zStart) || !isFinite(zWidth) || zWidth <= 0) return;
    var zEnd = zStart + zWidth;
    var total = parseFloat(lane.el.getAttribute("total_samples"));
    if (zStart === 0 && zWidth === total) { resetLaneZoom(lane); return; }
    var textOffsetPct = 100.0 * 3.0 / (parseFloat(lane.el.getAttribute("width")) || 1180);
    for (var i = 0; i < lane.groups.length; i++) {
        var g = lane.groups[i];
        var r = g.getElementsByTagName("rect")[0];
        var t = g.getElementsByTagName("text")[0];
        var x = parseFloat(r.getAttribute("fg:x"));
        var w = parseFloat(r.getAttribute("fg:w"));
        var y = parseFloat(r.getAttribute("y"));
        var end = x + w;
        g.classList.remove("hide", "parent");
        var isAncestor = y > zY;
        if (isAncestor && x <= zStart && end >= zEnd) {
            g.classList.add("parent");
            r.setAttribute("x", "0.0000%");
            r.setAttribute("width", "100.0000%");
            if (t) t.setAttribute("x", textOffsetPct.toFixed(4) + "%");
            updateLabel(lane, g, 100.0);
        } else if (!isAncestor && end > zStart && x < zEnd) {
            var nx1 = Math.max(0.0, (x - zStart) / zWidth * 100.0);
            var nx2 = Math.min(100.0, (end - zStart) / zWidth * 100.0);
            var nw = Math.max(0.0, nx2 - nx1);
            r.setAttribute("x", nx1.toFixed(4) + "%");
            r.setAttribute("width", nw.toFixed(4) + "%");
            if (t) t.setAttribute("x", (nx1 + textOffsetPct).toFixed(4) + "%");
            updateLabel(lane, g, nw);
        } else {
            g.classList.add("hide");
        }
    }
    if (lane.unzoomEl) lane.unzoomEl.classList.remove("hide");
    if (isSearching) applySearch(currentSearch);
}

function resetLaneZoom(lane) {
    for (var i = 0; i < lane.groups.length; i++) {
        var g = lane.groups[i];
        var r = g.getElementsByTagName("rect")[0];
        var t = g.getElementsByTagName("text")[0];
        g.classList.remove("hide", "parent");
        r.setAttribute("x", g.getAttribute("data-orig-x"));
        r.setAttribute("width", g.getAttribute("data-orig-w"));
        if (t) {
            t.setAttribute("x", g.getAttribute("data-orig-tx"));
            t.textContent = g.getAttribute("data-orig-text");
        }
    }
    if (lane.unzoomEl) lane.unzoomEl.classList.add("hide");
    if (isSearching) applySearch(currentSearch);
}

function toggleSearch() { if (isSearching) clearSearch(); else promptSearch(); }
function promptSearch() {
    var term = prompt("Enter a search term (regexp allowed)", currentSearch || "");
    if (term === null || term === "") { clearSearch(); return; }
    applySearch(term);
}
function clearSearch() {
    isSearching = false;
    currentSearch = null;
    for (var l = 0; l < lanes.length; l++) {
        var groups = lanes[l].groups;
        for (var i = 0; i < groups.length; i++) {
            var r = groups[i].getElementsByTagName("rect")[0];
            if (r) r.setAttribute("fill", groups[i].getAttribute("data-orig-fill"));
        }
    }
    if (searchEl) { searchEl.textContent = "Search"; searchEl.classList.remove("show"); }
    if (matchedEl) matchedEl.textContent = "";
}
function applySearch(term) {
    var re;
    try { re = new RegExp(term, "i"); } catch (e) { return; }
    isSearching = true;
    currentSearch = term;
    var summary = [];
    for (var l = 0; l < lanes.length; l++) {
        var lane = lanes[l];
        var intervals = [];
        for (var i = 0; i < lane.groups.length; i++) {
            var g = lane.groups[i];
            var r = g.getElementsByTagName("rect")[0];
            var name = frameName(g);
            if (!g.classList.contains("hide") && name !== "all" && re.test(name)) {
                r.setAttribute("fill", searchcolor);
                var sx = parseFloat(r.getAttribute("x"));
                var sw = parseFloat(r.getAttribute("width"));
                if (isFinite(sx) && isFinite(sw) && sw > 0) intervals.push([sx, sx + sw]);
            } else {
                r.setAttribute("fill", g.getAttribute("data-orig-fill"));
            }
        }
        intervals.sort(function(a, b) { return a[0] - b[0]; });
        var covered = 0.0, prevEnd = -1.0;
        for (var j = 0; j < intervals.length; j++) {
            var start = Math.max(intervals[j][0], prevEnd);
            if (intervals[j][1] > start) { covered += intervals[j][1] - start; prevEnd = intervals[j][1]; }
        }
        summary.push(lane.scope + " " + covered.toFixed(1) + "%");
    }
    if (searchEl) { searchEl.textContent = "Reset Search"; searchEl.classList.add("show"); }
    if (matchedEl) matchedEl.textContent = "Matched: " + summary.join(" | ");
}
"#;

/// Renders one or more independent flamegraph lanes stacked vertically in one
/// SVG document with per-lane scopes, units, zoom, and cross-lane search.
///
/// # Errors
///
/// Returns an `io::Error` when no lane contains valid stacks or writing fails.
#[allow(clippy::too_many_lines)]
pub fn render_multi_lane_flamegraph<W: Write>(
    options: &RenderOptions,
    lanes: &[FlamegraphLane],
    mut writer: W,
) -> io::Result<()> {
    struct PreparedLane<'a> {
        lane: &'a FlamegraphLane,
        kept: Vec<TimedFrame<'a>>,
        total_time: u64,
        delta_max: u128,
        depthmax: usize,
        header_y: usize,
        frames_y: usize,
        frames_height: usize,
    }

    validate_render_options(options)?;
    let font_size = options.font_size;
    let subtitle_height = if options.subtitle.is_some() {
        font_size * 2
    } else {
        0
    };
    let top_pad = font_size * 3 + subtitle_height + 8;
    let lane_header_height = font_size * 2 + 4;
    let lane_gap = 20;
    let bottom_pad = font_size * 2 + 12;
    let image_width = options.image_width;
    let frames_width = image_width.saturating_sub(2 * XPAD);
    let frames_width_f64 = usize_as_f64(frames_width.max(1));
    let text_x_offset_pct = 100.0 * 3.0 / frames_width_f64;
    let char_width_pct = 100.0 * usize_as_f64(font_size) * options.font_width / frames_width_f64;

    let mut prepared = Vec::new();
    let mut cursor_y = top_pad;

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
        let timemax_f64 = count_as_f64(merged.total_time);
        let minwidth_time = options.min_width * timemax_f64 / 100.0;
        let mut kept = Vec::new();
        let mut depthmax = 0usize;
        for frame in merged.frames {
            let width = frame.end_time.saturating_sub(frame.start_time);
            if count_as_f64(width) >= minwidth_time {
                depthmax = depthmax.max(frame.depth);
                kept.push(frame);
            }
        }
        let frames_height = (depthmax + 1) * options.frame_height;
        let header_y = cursor_y + font_size + 4;
        let frames_y = cursor_y + lane_header_height;
        cursor_y = frames_y + frames_height + lane_gap;
        prepared.push(PreparedLane {
            lane,
            kept,
            total_time: merged.total_time,
            delta_max: merged.delta_max,
            depthmax,
            header_y,
            frames_y,
            frames_height,
        });
    }

    if prepared.is_empty() {
        write_error_svg(options, &mut writer)?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "No stack counts found",
        ));
    }

    let image_height = cursor_y.saturating_sub(lane_gap) + bottom_pad;
    let details_y = image_height - (bottom_pad / 2);
    let title_y = font_size * 2;
    let subtitle_y = font_size * 4;
    let controls_y = font_size * 2;
    let font_type = escape_xml(&options.font_type);
    let uicolor = escape_xml(&options.uicolor);
    let title = escape_xml(&options.title);
    let searchcolor_js = escape_js_string(&options.search_color);

    write!(
        writer,
        r#"<?xml version="1.0" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg version="1.1" width="{image_width}" height="{image_height}" onload="init(evt)" viewBox="0 0 {image_width} {image_height}" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:fg="http://github.com/jonhoo/inferno">
<defs>
    <linearGradient id="background" y1="0" y2="1" x1="0" x2="0">
        <stop stop-color="{BACKGROUND_TOP}" offset="5%"/>
        <stop stop-color="{BACKGROUND_BOTTOM}" offset="95%"/>
    </linearGradient>
</defs>
<style type="text/css">
    text {{ font-family:{font_type}; font-size:{font_size}px; fill:{uicolor}; }}
    #title {{ text-anchor:middle; font-size:17px; }}
    #subtitle {{ text-anchor:middle; font-size:12px; fill:#a0a0a0; }}
    .lane-title {{ font-size:13px; font-weight:bold; }}
    .lane-unzoom {{ opacity:0.6; cursor:pointer; text-anchor:end; }}
    .lane-unzoom:hover {{ opacity:1.0; }}
    #search {{ opacity:0.5; cursor:pointer; }}
    #search:hover, #search.show {{ opacity:1.0; }}
    #matched {{ text-anchor:end; }}
    .lane-frames > *:hover {{ stroke:black; stroke-width:0.5; cursor:pointer; }}
    .hide {{ display:none; }}
    .parent {{ opacity:0.5; }}
</style>
<script type="text/ecmascript"><![CDATA[
var fontsize = {font_size};
var fontwidth = {font_width};
var xpad = {XPAD};
var searchcolor = "{searchcolor_js}";
{MULTI_LANE_VIEWER_JS}]]></script>
<rect x="0" y="0" width="100%" height="{image_height}" fill="url(#background)"/>
<text id="title" x="50%" y="{title_y}">{title}</text>
"#,
        font_width = options.font_width,
    )?;
    if let Some(subtitle) = &options.subtitle {
        writeln!(
            writer,
            r#"<text id="subtitle" x="50%" y="{subtitle_y}">{}</text>"#,
            escape_xml(subtitle)
        )?;
    }
    let search_x = image_width.saturating_sub(XPAD);
    writeln!(
        writer,
        r#"<text id="search" x="{search_x}" y="{controls_y}" text-anchor="end">Search</text>
<text id="details" x="{XPAD}" y="{details_y}"> </text>
<text id="matched" x="{search_x}" y="{details_y}" text-anchor="end"> </text>"#
    )?;

    let mut label_buf = String::new();
    let mut title_buf = String::new();
    for item in prepared {
        let lane = item.lane;
        let lane_id = escape_xml(&lane.id);
        let lane_scope = escape_xml(&lane.scope);
        let lane_unit = escape_xml(&lane.unit);
        let lane_count = escape_xml(&lane.count_name);
        let lane_title = escape_xml(&lane.title);
        let timemax_f64 = count_as_f64(item.total_time);
        let widthpertime_pct = 100.0 / timemax_f64;

        writeln!(
            writer,
            r#"<text class="lane-title" x="{XPAD}" y="{header_y}">{lane_title} [{lane_scope} · {lane_unit}]</text>
<text id="unzoom-{lane_id}" class="lane-unzoom hide" x="{search_x}" y="{header_y}">Reset Zoom</text>
<svg class="lane-frames" data-lane-id="{lane_id}" data-scope="{lane_scope}" data-unit="{lane_unit}" data-count-name="{lane_count}" x="{XPAD}" y="{frames_y}" width="{frames_width}" height="{frames_height}" total_samples="{timemax}">"#,
            header_y = item.header_y,
            frames_y = item.frames_y,
            frames_height = item.frames_height,
            timemax = item.total_time,
        )?;
        for frame in item.kept {
            let samples = frame.end_time - frame.start_time;
            let x1_pct = count_as_f64(frame.start_time) * widthpertime_pct;
            let w_pct = count_as_f64(samples) * widthpertime_pct;
            let y1 = item
                .frames_height
                .saturating_sub((frame.depth + 1) * options.frame_height)
                .saturating_add(FRAMEPAD);
            let y2 = item
                .frames_height
                .saturating_sub(frame.depth * options.frame_height);
            let rect_height = y2.saturating_sub(y1);
            let text_x_pct = x1_pct + text_x_offset_pct;
            let text_y = 3.0 + usize_as_f64(y1 + y2) / 2.0;
            let is_root = frame.function.is_empty() && frame.depth == 0;
            let decoded;
            let display_name = if is_root {
                "all"
            } else if matches!(lane.id.as_str(), "tasks_busy" | "tasks_scheduled")
                || (lane.id == "stitched_os_threads" && frame.function.starts_with("[task] "))
            {
                decoded = crate::folded::task_frame_text(frame.function);
                &decoded
            } else {
                deannotate(frame.function)
            };
            let samples_txt = format_grouped_samples(samples, options.factor);
            title_buf.clear();
            if is_root {
                let _ = write!(title_buf, "all ({samples_txt} {lane_count}, 100%)");
            } else {
                let pct = 100.0 * count_as_f64(samples) / timemax_f64;
                let _ = write!(
                    title_buf,
                    "{} ({samples_txt} {lane_count}, {pct:.2}%)",
                    escape_xml(display_name)
                );
            }
            let (r, g, b) = frame_color(
                frame.function,
                display_name,
                frame.delta,
                item.delta_max,
                options.negate_differentials,
            );
            label_buf.clear();
            if !is_root && char_width_pct > 0.0 {
                let fitchars = f64_to_usize_trunc(w_pct / char_width_pct);
                if fitchars >= 3 {
                    if display_name.chars().count() <= fitchars {
                        label_buf.push_str(&escape_xml(display_name));
                    } else {
                        let truncated: String = display_name.chars().take(fitchars - 2).collect();
                        label_buf.push_str(&escape_xml(&truncated));
                        label_buf.push_str("..");
                    }
                }
            }
            writeln!(
                writer,
                r#"<g><title>{title_buf}</title><rect x="{x1_pct:.4}%" y="{y1}" width="{w_pct:.4}%" height="{rect_height}" fill="rgb({r},{g},{b})" rx="2" ry="2" fg:x="{start}" fg:w="{samples}"/><text x="{text_x_pct:.4}%" y="{text_y:.2}">{label_buf}</text></g>"#,
                start = frame.start_time,
            )?;
        }
        let _ = item.depthmax;
        writeln!(writer, "</svg>")?;
    }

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
<defs><linearGradient id="background" y1="0" y2="1" x1="0" x2="0"><stop stop-color="{BACKGROUND_TOP}" offset="5%"/><stop stop-color="{BACKGROUND_BOTTOM}" offset="95%"/></linearGradient></defs>
<style type="text/css">text {{ font-family:{font_type}; font-size:{font_size}px; fill:{uicolor}; }} #title {{ text-anchor:middle; font-size:17px; }}</style>
<rect x="0" y="0" width="100%" height="{height}" fill="url(#background)"/>
<text id="title" x="50%" y="{title_y}">{title}</text>
<text x="50%" y="{message_y}" text-anchor="middle">{ERROR_MESSAGE}</text>
</svg>
"#
    )
}

#[allow(clippy::too_many_lines)]
fn write_flamegraph_svg<W: Write>(
    options: &RenderOptions,
    merged: &MergedStacks<'_>,
    writer: &mut W,
) -> io::Result<()> {
    let timemax = merged.total_time;
    let timemax_f64 = count_as_f64(timemax);
    let widthpertime_pct = 100.0 / timemax_f64;
    let minwidth_time = options.min_width / widthpertime_pct;

    let mut kept = Vec::with_capacity(merged.frames.len());
    let mut depthmax = 0_usize;
    for frame in &merged.frames {
        let width = frame.end_time.saturating_sub(frame.start_time);
        if count_as_f64(width) >= minwidth_time {
            depthmax = depthmax.max(frame.depth);
            kept.push(frame);
        }
    }

    let font_size = options.font_size;
    let subtitle_height = if options.subtitle.is_some() {
        font_size.checked_mul(2).ok_or_else(layout_overflow)?
    } else {
        0
    };
    let (ypad1, ypad2) = match options.direction {
        Direction::Straight => (
            font_size
                .checked_mul(3)
                .and_then(|v| v.checked_add(subtitle_height))
                .ok_or_else(layout_overflow)?,
            font_size
                .checked_mul(2)
                .and_then(|v| v.checked_add(10))
                .ok_or_else(layout_overflow)?,
        ),
        Direction::Inverted => (
            font_size
                .checked_mul(4)
                .and_then(|v| v.checked_add(subtitle_height))
                .and_then(|v| v.checked_add(4))
                .ok_or_else(layout_overflow)?,
            font_size.checked_add(10).ok_or_else(layout_overflow)?,
        ),
    };
    let image_width = options.image_width;
    let image_height = depthmax
        .checked_add(1)
        .and_then(|levels| levels.checked_mul(options.frame_height))
        .and_then(|h| h.checked_add(ypad1))
        .and_then(|h| h.checked_add(ypad2))
        .ok_or_else(layout_overflow)?;
    let frames_width = image_width.saturating_sub(2 * XPAD);

    let details_y = match options.direction {
        Direction::Straight => image_height.saturating_sub(ypad2 / 2),
        Direction::Inverted => ypad1.saturating_sub(font_size),
    };
    let title_y = font_size.checked_mul(2).ok_or_else(layout_overflow)?;
    let subtitle_y = font_size.checked_mul(4).ok_or_else(layout_overflow)?;
    let controls_y = font_size.checked_mul(2).ok_or_else(layout_overflow)?;

    let font_type = escape_xml(&options.font_type);
    let uicolor = escape_xml(&options.uicolor);
    let stroke_color = escape_xml(&options.stroke_color);
    let title = escape_xml(&options.title);
    let inverted_js = matches!(options.direction, Direction::Inverted);
    let nametype_js = escape_js_string(&options.name_type);
    let searchcolor_js = escape_js_string(&options.search_color);

    let stroke_css = if options.stroke_color == "none" {
        String::new()
    } else {
        format!(" #frames rect {{ stroke:{stroke_color}; }}")
    };

    write!(
        writer,
        r#"<?xml version="1.0" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg version="1.1" width="{image_width}" height="{image_height}" onload="init(evt)" viewBox="0 0 {image_width} {image_height}" xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:fg="http://github.com/jonhoo/inferno">
<defs>
    <linearGradient id="background" y1="0" y2="1" x1="0" x2="0">
        <stop stop-color="{BACKGROUND_TOP}" offset="5%"/>
        <stop stop-color="{BACKGROUND_BOTTOM}" offset="95%"/>
    </linearGradient>
</defs>
<style type="text/css">
    text {{ font-family:{font_type}; font-size:{font_size}px; fill:{uicolor}; }}
    #title {{ text-anchor:middle; font-size:17px; }}
    #subtitle {{ text-anchor:middle; font-size:12px; fill:#a0a0a0; }}
    #search, #unzoom {{ opacity:0.5; cursor:pointer; }}
    #search:hover, #search.show, #unzoom:hover {{ opacity:1.0; }}
    #matched {{ text-anchor:end; }}
    #frames > *:hover {{ stroke:black; stroke-width:0.5; cursor:pointer; }}
    .hide {{ display:none; }}
    .parent {{ opacity:0.5; }}{stroke_css}
</style>
<script type="text/ecmascript"><![CDATA[
var nametype = "{nametype_js}";
var fontsize = {font_size};
var fontwidth = {font_width};
var xpad = {XPAD};
var inverted = {inverted_js};
var searchcolor = "{searchcolor_js}";
{VIEWER_JS}]]></script>
<rect x="0" y="0" width="100%" height="{image_height}" fill="url(#background)"/>
<text id="title" x="50%" y="{title_y}">{title}</text>
"#,
        font_width = options.font_width,
    )?;

    if let Some(subtitle) = &options.subtitle {
        let subtitle = escape_xml(subtitle);
        writeln!(
            writer,
            r#"<text id="subtitle" x="50%" y="{subtitle_y}">{subtitle}</text>"#
        )?;
    }

    writeln!(
        writer,
        r#"<text id="details" x="{XPAD}" y="{details_y}"> </text>
<text id="unzoom" class="hide" x="{XPAD}" y="{controls_y}">Reset Zoom</text>
<text id="search" x="{search_x}" y="{controls_y}" text-anchor="end">Search</text>
<text id="matched" x="{search_x}" y="{details_y}" text-anchor="end"> </text>
<svg id="frames" x="{XPAD}" width="{frames_width}" total_samples="{timemax}">"#,
        search_x = image_width.saturating_sub(XPAD),
    )?;

    let frames_width_f64 = usize_as_f64(frames_width.max(1));
    let text_x_offset_pct = 100.0 * 3.0 / frames_width_f64;
    let char_width_pct = 100.0 * usize_as_f64(font_size) * options.font_width / frames_width_f64;
    let count_name_escaped = escape_xml(&options.count_name);

    let mut label_buf = String::new();
    let mut title_buf = String::new();

    for frame in kept {
        let samples = frame.end_time - frame.start_time;
        let x1_pct = count_as_f64(frame.start_time) * widthpertime_pct;
        let x2_pct = count_as_f64(frame.end_time) * widthpertime_pct;
        let w_pct = x2_pct - x1_pct;

        let (y1, y2) = match options.direction {
            Direction::Straight => {
                let bottom = image_height.saturating_sub(ypad2);
                let frame_bottom = frame
                    .depth
                    .checked_mul(options.frame_height)
                    .ok_or_else(layout_overflow)?;
                let frame_top = frame
                    .depth
                    .checked_add(1)
                    .and_then(|d| d.checked_mul(options.frame_height))
                    .ok_or_else(layout_overflow)?;
                (
                    bottom.saturating_sub(frame_top).saturating_add(FRAMEPAD),
                    bottom.saturating_sub(frame_bottom),
                )
            }
            Direction::Inverted => {
                let frame_top = frame
                    .depth
                    .checked_mul(options.frame_height)
                    .and_then(|h| ypad1.checked_add(h))
                    .ok_or_else(layout_overflow)?;
                let frame_bottom = frame
                    .depth
                    .checked_add(1)
                    .and_then(|d| d.checked_mul(options.frame_height))
                    .and_then(|h| ypad1.checked_add(h))
                    .ok_or_else(layout_overflow)?;
                (frame_top, frame_bottom.saturating_sub(FRAMEPAD))
            }
        };
        let rect_height = y2.saturating_sub(y1);
        let text_x_pct = x1_pct + text_x_offset_pct;
        let text_y = 3.0 + usize_as_f64(y1.checked_add(y2).ok_or_else(layout_overflow)?) / 2.0;

        let is_root = frame.function.is_empty() && frame.depth == 0;
        let display_name = if is_root {
            "all"
        } else {
            deannotate(frame.function)
        };

        let samples_txt = format_grouped_samples(samples, options.factor);
        title_buf.clear();
        if is_root {
            let _ = write!(title_buf, "all ({samples_txt} {count_name_escaped}, 100%)");
        } else {
            let pct = 100.0 * count_as_f64(samples) / timemax_f64;
            let escaped_name = escape_xml(display_name);
            if let Some(raw_delta) = frame.delta {
                let delta = if options.negate_differentials {
                    -raw_delta
                } else {
                    raw_delta
                };
                if delta == 0 {
                    let _ = write!(
                        title_buf,
                        "{escaped_name} ({samples_txt} {count_name_escaped}, {pct:.2}%; 0.00%)"
                    );
                } else {
                    let delta_pct = 100.0 * i128_as_f64(delta) / timemax_f64;
                    let _ = write!(
                        title_buf,
                        "{escaped_name} ({samples_txt} {count_name_escaped}, {pct:.2}%; {delta_pct:+.2}%)"
                    );
                }
            } else {
                let _ = write!(
                    title_buf,
                    "{escaped_name} ({samples_txt} {count_name_escaped}, {pct:.2}%)"
                );
            }
        }

        let (r, g, b) = frame_color(
            frame.function,
            display_name,
            frame.delta,
            merged.delta_max,
            options.negate_differentials,
        );

        label_buf.clear();
        if !is_root && char_width_pct > 0.0 {
            let fitchars = f64_to_usize_trunc(w_pct / char_width_pct);
            if fitchars >= 3 {
                if display_name.chars().count() <= fitchars {
                    label_buf.push_str(&escape_xml(display_name));
                } else {
                    let truncated: String = display_name.chars().take(fitchars - 2).collect();
                    label_buf.push_str(&escape_xml(&truncated));
                    label_buf.push_str("..");
                }
            }
        }

        writeln!(
            writer,
            r#"<g><title>{title_buf}</title><rect x="{x1_pct:.4}%" y="{y1}" width="{w_pct:.4}%" height="{rect_height}" fill="rgb({r},{g},{b})" rx="2" ry="2" fg:x="{start}" fg:w="{samples}"/><text x="{text_x_pct:.4}%" y="{text_y:.2}">{label_buf}</text></g>"#,
            start = frame.start_time,
        )?;
    }

    writeln!(writer, "</svg>\n</svg>")
}

fn deannotate(function: &str) -> &str {
    for suffix in ["_[k]", "_[w]", "_[i]", "_[j]"] {
        if let Some(stripped) = function.strip_suffix(suffix) {
            return stripped;
        }
    }
    function
}

fn frame_color(
    raw_function: &str,
    display_name: &str,
    delta: Option<i128>,
    delta_max: u128,
    negate_differentials: bool,
) -> (u8, u8, u8) {
    if raw_function == "--" {
        return (160, 160, 160);
    }
    if raw_function == "-" {
        return (200, 200, 200);
    }
    if let Some(raw_delta) = delta {
        let delta = if negate_differentials {
            -raw_delta
        } else {
            raw_delta
        };
        return color_scale(delta, delta_max);
    }
    hot_palette_color(display_name)
}

fn color_scale(value: i128, max: u128) -> (u8, u8, u8) {
    if value == 0 || max == 0 {
        return (250, 250, 250);
    }
    let abs_val = value.unsigned_abs().min(max);
    let ratio = u128_as_f64(max - abs_val) / u128_as_f64(max);
    let c = f64_to_u8_clamped(100.0 + 150.0 * ratio);
    if value > 0 { (255, c, c) } else { (c, c, 255) }
}

fn hot_palette_color(name: &str) -> (u8, u8, u8) {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    // Mix bits cleanly before extracting three independent channels in [0, 1).
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    let v1 = f64::from(u16::try_from(hash & 0xffff).expect("16-bit mask")) / 65_536.0;
    let v2 = f64::from(u16::try_from((hash >> 16) & 0xffff).expect("16-bit mask")) / 65_536.0;
    let v3 = f64::from(u16::try_from((hash >> 32) & 0xffff).expect("16-bit mask")) / 65_536.0;
    let r = 205 + f64_to_u8_clamped(50.0 * v3);
    let g = f64_to_u8_clamped(230.0 * v1);
    let b = f64_to_u8_clamped(55.0 * v2);
    (r, g, b)
}

fn is_xml_1_0_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n'
            | '\r'
            | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}'
    )
}

fn escape_xml(input: &str) -> String {
    let filtered;
    let sanitized = if input.chars().all(is_xml_1_0_char) {
        input
    } else {
        filtered = input
            .chars()
            .filter(|&ch| is_xml_1_0_char(ch))
            .collect::<String>();
        &filtered
    };
    let escaped = quick_xml::escape::escape(sanitized);
    if !escaped.as_bytes().contains(&b'\r') {
        return escaped.into_owned();
    }
    let mut out = String::with_capacity(escaped.len() + 4);
    for ch in escaped.chars() {
        if ch == '\r' {
            out.push_str("&#13;");
        } else {
            out.push(ch);
        }
    }
    out
}

fn escape_js_string(input: &str) -> String {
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
                let _ = write!(out, "\\u{:04x}", u32::from(ch));
            }
            _ => out.push(ch),
        }
    }
    out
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

fn f64_to_u8_clamped(value: f64) -> u8 {
    let clamped = value.clamp(0.0, 255.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        clamped.round() as u8
    }
}

fn f64_to_usize_trunc(value: f64) -> usize {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        value.trunc() as usize
    }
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
        assert!(text.contains("OS Worker Threads [os_threads · microseconds]"));
        assert!(text.contains("Tokio Tasks (Busy) [tasks_busy · nanoseconds]"));
        assert!(text.contains("all (2,000 us, 100%)"));
        assert!(text.contains("x=\"0.2542%\""));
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
        // 5% of 1200px = 60px -> ~8 chars fit -> truncated with "..".
        assert!(text.contains("very_l..</text>"), "{text}");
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
        assert!(text.contains("#frames rect { stroke:#222222; }"));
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
        assert!(
            text.contains("100.0 * fontsize * fontwidth / frameAreaWidth;"),
            "{text}"
        );
        assert!(text.contains("100.0 * 3.0 / frameAreaWidth;"), "{text}");
    }
}
