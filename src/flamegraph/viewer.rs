//! Interactive SVG viewer scripts for Hot Lap flamegraphs.
//!
//! Both scripts are embedded in the rendered SVG inside a `CDATA` section, so
//! neither may contain the `CDATA` terminator sequence. They rely on globals
//! written by the surrounding renderer before the script runs.

/// Viewer script for a single flamegraph SVG (`#frames`).
///
/// Expects the renderer to inject `nametype`, `fontsize`, `fontwidth`, `xpad`,
/// `inverted`, `searchcolor`, `countname`, and `frameareawidth` as script
/// globals.
pub(crate) const SINGLE_LANE_VIEWER_JS: &str = r#"
"use strict";
var framesSvg, detailsEl, unzoomEl, searchEl, matchedEl, themeEl;
var frameNodes = [];
var initialized = false;
var totalSamples = 0;
var zoomed = false, zoomStart = 0, zoomWidth = 0, zoomY = 0;
var currentSearch = null;
var measureCtx = null;
var activeFrame = null;

function init() {
    if (initialized) return;
    framesSvg = document.getElementById("frames");
    if (!framesSvg) return;
    initialized = true;
    detailsEl = document.getElementById("details");
    unzoomEl = document.getElementById("unzoom");
    searchEl = document.getElementById("search");
    matchedEl = document.getElementById("matched");
    themeEl = document.getElementById("theme-toggle");
    measureCtx = makeMeasurer();
    if (framesSvg) {
        totalSamples = parseFloat(framesSvg.getAttribute("total_samples")) || 0;
        zoomWidth = totalSamples;
        var groups = framesSvg.children;
        for (var i = 0; i < groups.length; i++) {
            var g = groups[i];
            if (String(g.tagName).toLowerCase() !== "g") continue;
            var rect = g.getElementsByTagName("rect")[0];
            if (!rect) continue;
            frameNodes.push(g);
            g.setAttribute("data-orig-x", rect.getAttribute("x") || "0");
            g.setAttribute("data-orig-w", rect.getAttribute("width") || "0");
            g.setAttribute("data-orig-rx", rect.getAttribute("rx") || "");
            g.setAttribute("data-orig-fill", rect.getAttribute("fill") || "");
            var label = labelText(g);
            if (label) g.setAttribute("data-orig-tx", label.getAttribute("x") || "0");
            bindFrame(g);
        }
        for (var j = 0; j < frameNodes.length; j++) {
            var frame = frameNodes[j];
            var frameRect = frame.getElementsByTagName("rect")[0];
            updateFrameText(frame, parseFloat(frameRect.getAttribute("x")) || 0, parseFloat(frameRect.getAttribute("width")) || 0, true);
            frame.setAttribute("tabindex", j === 0 ? "0" : "-1");
        }
        if (frameNodes.length) {
            activeFrame = frameNodes[0];
            inspectFrame(defaultStatusFrame(frameNodes));
        }
        setResetDisabled(true);
        if (matchedEl && !matchedEl.textContent) matchedEl.textContent = frameNodes.length + " frames";
    }
    if (unzoomEl) {
        unzoomEl.addEventListener("click", resetZoom);
        activateOnKey(unzoomEl, resetZoom);
    }
    if (searchEl) {
        searchEl.addEventListener("click", toggleSearch);
        activateOnKey(searchEl, toggleSearch);
    }
    if (themeEl) {
        themeEl.addEventListener("click", toggleTheme);
        activateOnKey(themeEl, toggleTheme);
    }
    window.addEventListener("keydown", onKeyDown);
}

function bindFrame(g) {
    g.addEventListener("mouseenter", function() { inspectFrame(g); });
    g.addEventListener("mouseleave", clearDetails);
    g.addEventListener("focus", function() { setActiveFrame(g); inspectFrame(g); });
    g.addEventListener("blur", clearDetails);
    g.addEventListener("click", function(evt) { evt.preventDefault(); zoomFrame(g); });
    g.addEventListener("keydown", onFrameKeyDown);
}

function hasClass(element, name) {
    return (" " + (element.getAttribute("class") || "") + " ").indexOf(" " + name + " ") >= 0;
}

function frameTitle(g) {
    var title = g.getElementsByTagName("title")[0];
    return title ? (title.textContent || "") : "";
}

function frameName(g) {
    var title = frameTitle(g);
    var idx = title.lastIndexOf(" (");
    if (idx >= 0) return title.slice(0, idx);
    var aria = g.getAttribute("aria-label");
    if (aria) {
        var cut = aria.indexOf(", inclusive ");
        return cut >= 0 ? aria.slice(0, cut) : aria;
    }
    return title;
}

function labelText(g) {
    var texts = g.getElementsByTagName("text");
    for (var i = 0; i < texts.length; i++) {
        if (!hasClass(texts[i], "pc")) return texts[i];
    }
    return null;
}

function percentText(g) {
    var texts = g.getElementsByTagName("text");
    for (var i = 0; i < texts.length; i++) {
        if (hasClass(texts[i], "pc")) return texts[i];
    }
    return null;
}

function makeMeasurer() {
    try {
        var canvas = document.createElementNS
            ? document.createElementNS("http://www.w3.org/1999/xhtml", "canvas")
            : (document.createElement ? document.createElement("canvas") : null);
        if (!canvas || !canvas.getContext) return null;
        var ctx = canvas.getContext("2d");
        if (!ctx) return null;
        ctx.font = "500 " + fontsize + "px ui-monospace, 'SFMono-Regular', Menlo, Consolas, monospace";
        return ctx;
    } catch (err) {
        return null;
    }
}

function textWidth(value) {
    if (measureCtx && measureCtx.measureText) return measureCtx.measureText(value).width;
    return value.length * fontsize * fontwidth;
}

function fitLabel(name, available) {
    if (!(available >= 21)) return "";
    if (textWidth(name) <= available) return name;
    if (name.indexOf("task ") === 0) {
        var suffix = name.slice(5);
        if (suffix) {
            var shortened = "\u2026" + suffix;
            if (textWidth(shortened) <= available) return shortened;
            return "";
        }
    }
    var chars = typeof Array.from === "function" ? Array.from(name) : name.split("");
    while (chars.length > 2) {
        chars.pop();
        var candidate = chars.join("") + "\u2026";
        if (textWidth(candidate) <= available) return candidate;
    }
    return "";
}

function fgAttr(rect, localName) {
    var value = rect.getAttribute("fg:" + localName);
    if (value !== null && value !== "") return value;
    if (rect.getAttributeNS) {
        return rect.getAttributeNS("http://github.com/jonhoo/inferno", localName);
    }
    return null;
}

function updateFrameText(g, rectX, rectWidth, keepX) {
    var label = fitLabel(frameName(g), rectWidth - 14);
    var text = labelText(g);
    if (!text) {
        if (!label || !document.createElementNS) return;
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) return;
        var ry = parseFloat(rect.getAttribute("y")) || 0;
        var rh = parseFloat(rect.getAttribute("height")) || 22.5;
        text = document.createElementNS("http://www.w3.org/2000/svg", "text");
        text.setAttribute("y", (ry + rh * 0.5 + fontsize * 0.34).toFixed(1));
        g.appendChild(text);
    }
    text.textContent = label;
    var textX = rectX + 7;
    if (keepX) {
        var original = parseFloat(g.getAttribute("data-orig-tx"));
        if (isFinite(original)) textX = original;
    }
    text.setAttribute("x", textX.toFixed(2));
    var pc = percentText(g);
    if (pc) {
        var labelWidth = textWidth(label);
        var show = rectWidth > 150 && rectWidth > labelWidth + 83;
        pc.setAttribute("visibility", show ? "visible" : "hidden");
        if (show) pc.setAttribute("x", (rectX + rectWidth - 8).toFixed(2));
    }
}

function areaWidth() {
    var width = 0;
    if (typeof frameareawidth !== "undefined") width = parseFloat(frameareawidth);
    if (!isFinite(width) || width <= 0) width = parseFloat(framesSvg ? framesSvg.getAttribute("width") : "0");
    if (!isFinite(width) || width <= 0) width = 1180;
    return width;
}

function formatCount(value) {
    if (!isFinite(value)) return "0";
    try {
        return value.toLocaleString("en-US");
    } catch (err) {
        return String(value);
    }
}

function defaultStatusFrame(list) {
    return list.length > 1 ? list[1] : list[0];
}

function setResetDisabled(disabled) {
    if (!unzoomEl) return;
    if (disabled) {
        unzoomEl.classList.add("control-disabled");
        unzoomEl.setAttribute("aria-disabled", "true");
    } else {
        unzoomEl.classList.remove("control-disabled");
        unzoomEl.setAttribute("aria-disabled", "false");
    }
}

function setTextById(id, value) {
    var node = document.getElementById(id);
    if (node) node.textContent = value;
}

function inspectFrame(g) {
    if (!g) return;
    var rect = g.getElementsByTagName("rect")[0];
    if (!rect) return;
    var name = frameName(g);
    var inclusive = parseFloat(fgAttr(rect, "w"));
    if (!isFinite(inclusive)) inclusive = 0;
    var selfValue = parseFloat(g.getAttribute("data-self"));
    if (!isFinite(selfValue)) selfValue = 0;
    var total = totalSamples > 0 ? totalSamples : 1;
    var inclusivePct = (100 * inclusive / total).toFixed(2) + "%";
    var selfPct = (100 * selfValue / total).toFixed(2) + "%";
    var incCount = formatCount(inclusive) + " " + countname;
    var selfCount = formatCount(selfValue) + " " + countname;
    setTextById("details-name", name);
    setTextById("details-inc-val", incCount);
    setTextById("details-inc-pct", inclusivePct);
    setTextById("details-self-val", selfCount);
    setTextById("details-self-pct", selfPct);
    if (detailsEl) {
        detailsEl.textContent = name + " \u00b7 inclusive " + incCount + " (" + inclusivePct + ") \u00b7 self " + selfCount + " (" + selfPct + ")";
    }
}

function clearDetails() {
    inspectFrame(activeFrame || defaultStatusFrame(frameNodes));
}

function setActiveFrame(g) {
    if (activeFrame && activeFrame !== g) activeFrame.setAttribute("tabindex", "-1");
    activeFrame = g;
    if (g) g.setAttribute("tabindex", "0");
}

function visibleFrames() {
    var result = [];
    for (var i = 0; i < frameNodes.length; i++) {
        if (!hasClass(frameNodes[i], "hide")) result.push(frameNodes[i]);
    }
    return result;
}

function zoomFrame(g) {
    if (!framesSvg) return;
    var rect = g.getElementsByTagName("rect")[0];
    if (!rect) return;
    var zStart = parseFloat(fgAttr(rect, "x"));
    var zWidth = parseFloat(fgAttr(rect, "w"));
    var zY = parseFloat(rect.getAttribute("y"));
    if (!isFinite(zStart) || !isFinite(zWidth) || zWidth <= 0) return;
    if (zoomed && zStart === zoomStart && zWidth === zoomWidth) { resetZoom(); return; }
    if (zStart <= 0 && zWidth >= totalSamples) { resetZoom(); return; }
    zoomed = true;
    zoomStart = zStart;
    zoomWidth = zWidth;
    zoomY = isFinite(zY) ? zY : 0;
    layoutZoomed();
    setResetDisabled(false);
    afterLayout();
    if (g.focus) g.focus();
}

function layoutZoomed() {
    var width = areaWidth();
    if (!(zoomWidth > 0)) return;
    var zEnd = zoomStart + zoomWidth;
    for (var i = 0; i < frameNodes.length; i++) {
        var g = frameNodes[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        var x = parseFloat(fgAttr(rect, "x"));
        var w = parseFloat(fgAttr(rect, "w"));
        var y = parseFloat(rect.getAttribute("y")) || 0;
        if (!isFinite(x) || !isFinite(w) || w <= 0) continue;
        var end = x + w;
        g.classList.remove("hide", "parent", "ancestor");
        if (end <= zoomStart || x >= zEnd) { g.classList.add("hide"); continue; }
        var isAncestor = (inverted ? y < zoomY : y > zoomY) && x <= zoomStart && end >= zEnd;
        var left, span;
        if (isAncestor) {
            left = 0;
            span = width;
            g.classList.add("parent");
            g.classList.add("ancestor");
        } else {
            left = width * Math.max(0, x - zoomStart) / zoomWidth;
            var right = width * Math.min(zoomWidth, end - zoomStart) / zoomWidth;
            span = Math.max(0, right - left);
        }
        var gap = Math.min(1.3, span * 0.14);
        var radius = Math.min(3.0, span * 0.15);
        var rectX = left + gap / 2;
        var rectWidth = Math.max(0.1, span - gap);
        rect.setAttribute("x", rectX.toFixed(4));
        rect.setAttribute("width", rectWidth.toFixed(4));
        rect.setAttribute("rx", radius.toFixed(4));
        updateFrameText(g, rectX, rectWidth, false);
    }
}

function restoreAll() {
    for (var i = 0; i < frameNodes.length; i++) {
        var g = frameNodes[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        g.classList.remove("hide", "parent", "ancestor");
        rect.setAttribute("x", g.getAttribute("data-orig-x") || "0");
        rect.setAttribute("width", g.getAttribute("data-orig-w") || "0");
        var rx = g.getAttribute("data-orig-rx");
        if (rx) rect.setAttribute("rx", rx); else rect.removeAttribute("rx");
        updateFrameText(g, parseFloat(rect.getAttribute("x")) || 0, parseFloat(rect.getAttribute("width")) || 0, true);
    }
}

function resetZoom() {
    zoomed = false;
    zoomStart = 0;
    zoomWidth = totalSamples;
    zoomY = 0;
    restoreAll();
    setResetDisabled(true);
    afterLayout();
}

function afterLayout() {
    if (!activeFrame || hasClass(activeFrame, "hide")) {
        var visible = visibleFrames();
        setActiveFrame(visible.length ? visible[0] : null);
    }
    if (currentSearch !== null) applySearch(currentSearch);
}

function onKeyDown(evt) {
    var key = evt.key;
    if (key === "/" || (key === "f" && (evt.ctrlKey || evt.metaKey))) {
        evt.preventDefault();
        promptSearch();
    } else if (key === "Escape") {
        if (currentSearch !== null) clearSearch();
        else resetZoom();
    }
}

function onFrameKeyDown(evt) {
    var g = evt.currentTarget;
    var key = evt.key;
    if (key === "Enter" || key === " " || key === "Spacebar") {
        evt.preventDefault();
        zoomFrame(g);
        return;
    }
    if (key === "ArrowUp" || key === "ArrowDown") {
        evt.preventDefault();
        focusFrame(verticalNeighbor(g, key === "ArrowUp" ? -1 : 1));
        return;
    }
    if (key === "ArrowRight" || key === "ArrowLeft" || key === "Home" || key === "End") {
        evt.preventDefault();
        var visible = visibleFrames();
        var next = null;
        if (key === "Home") next = visible[0];
        else if (key === "End") next = visible[visible.length - 1];
        else {
            var index = visible.indexOf(g);
            next = visible[index + (key === "ArrowRight" ? 1 : -1)];
        }
        focusFrame(next);
    }
}

function focusFrame(g) {
    if (!g) return;
    setActiveFrame(g);
    if (g.focus) g.focus();
}

function verticalNeighbor(g, direction) {
    var rect = g.getElementsByTagName("rect")[0];
    if (!rect) return null;
    var x = parseFloat(rect.getAttribute("x")) || 0;
    var w = parseFloat(rect.getAttribute("width")) || 0;
    var y = parseFloat(rect.getAttribute("y")) || 0;
    var visible = visibleFrames();
    var rows = [];
    for (var i = 0; i < visible.length; i++) {
        var rowRect = visible[i].getElementsByTagName("rect")[0];
        if (!rowRect) continue;
        var rowY = parseFloat(rowRect.getAttribute("y")) || 0;
        if (rows.indexOf(rowY) < 0) rows.push(rowY);
    }
    rows.sort(function(a, b) { return a - b; });
    var index = rows.indexOf(y);
    if (index < 0) return null;
    var target = rows[index + direction];
    if (typeof target === "undefined") return null;
    var best = null;
    var bestOverlap = 0;
    for (var j = 0; j < visible.length; j++) {
        var candidate = visible[j];
        var candidateRect = candidate.getElementsByTagName("rect")[0];
        if (!candidateRect) continue;
        if ((parseFloat(candidateRect.getAttribute("y")) || 0) !== target) continue;
        var cx = parseFloat(candidateRect.getAttribute("x")) || 0;
        var cw = parseFloat(candidateRect.getAttribute("width")) || 0;
        var overlap = Math.min(x + w, cx + cw) - Math.max(x, cx);
        if (overlap > bestOverlap) { bestOverlap = overlap; best = candidate; }
    }
    return best;
}

function activateOnKey(element, action) {
    element.addEventListener("keydown", function(evt) {
        if (evt.key === "Enter" || evt.key === " ") {
            evt.preventDefault();
            action();
        }
    });
}

function toggleTheme() {
    var root = document.documentElement;
    var dark;
    if (root.classList.contains("dark")) dark = true;
    else if (root.classList.contains("light")) dark = false;
    else dark = !!(window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches);
    if (dark) {
        root.classList.remove("dark");
        root.classList.add("light");
    } else {
        root.classList.remove("light");
        root.classList.add("dark");
    }
}

function toggleSearch() {
    if (currentSearch !== null) clearSearch();
    else promptSearch();
}

function promptSearch() {
    var term = prompt("Enter a search term (regexp allowed, e.g. ^ext4_)", currentSearch || "");
    if (term === null || term === "") { clearSearch(); return; }
    applySearch(term);
}

function setSearchLabel(value) {
    if (!searchEl) return;
    var texts = searchEl.getElementsByTagName("text");
    for (var i = 0; i < texts.length; i++) {
        if (hasClass(texts[i], "search-placeholder")) {
            texts[i].textContent = value;
            return;
        }
    }
    var label = texts[0] || searchEl;
    label.textContent = value;
}

function clearHighlights() {
    for (var i = 0; i < frameNodes.length; i++) {
        var g = frameNodes[i];
        g.classList.remove("found");
    }
}

function clearSearch() {
    currentSearch = null;
    clearHighlights();
    setSearchLabel("Search frames");
    if (searchEl) searchEl.classList.remove("show");
    if (matchedEl) {
        matchedEl.textContent = frameNodes.length + " frames";
        matchedEl.classList.remove("error");
    }
}

function applySearch(term) {
    var pattern;
    try {
        pattern = new RegExp(term, "i");
    } catch (err) {
        currentSearch = term;
        clearHighlights();
        setSearchLabel(term);
        if (searchEl) searchEl.classList.remove("show");
        if (matchedEl) {
            matchedEl.textContent = "Invalid regular expression";
            matchedEl.classList.add("error");
        }
        return;
    }
    currentSearch = term;
    var intervals = [];
    var count = 0;
    for (var i = 0; i < frameNodes.length; i++) {
        var g = frameNodes[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        var name = frameName(g);
        var matches = !hasClass(g, "hide") && name !== "all" && pattern.test(name);
        if (matches) g.classList.add("found"); else g.classList.remove("found");
        if (matches) {
            count += 1;
            var sx = parseFloat(rect.getAttribute("x")) || 0;
            var sw = parseFloat(rect.getAttribute("width")) || 0;
            if (sw > 0) intervals.push([sx, sx + sw]);
        }
    }
    var coveredPct = unionPercent(intervals, areaWidth());
    setSearchLabel(term);
    if (searchEl) searchEl.classList.add("show");
    if (matchedEl) {
        matchedEl.classList.remove("error");
        matchedEl.textContent = count + " " + (count === 1 ? "match" : "matches") + " \u00b7 " + coveredPct.toFixed(1) + "%";
    }
}

function unionPercent(intervals, width) {
    intervals.sort(function(a, b) { return a[0] - b[0]; });
    var covered = 0;
    var previousEnd = -1;
    for (var i = 0; i < intervals.length; i++) {
        var start = Math.max(intervals[i][0], previousEnd);
        if (intervals[i][1] > start) {
            covered += intervals[i][1] - start;
            previousEnd = intervals[i][1];
        }
    }
    if (!(width > 0)) return 0;
    return Math.min(100, 100 * covered / width);
}
if (typeof document !== "undefined" && document.readyState && document.readyState !== "loading") {
    init();
} else if (typeof document !== "undefined" && document.addEventListener) {
    document.addEventListener("DOMContentLoaded", init);
}
"#;

/// Viewer script for a multi-lane flamegraph SVG.
///
/// Expects the renderer to inject `fontsize`, `fontwidth`, `xpad`, and
/// `searchcolor` as script globals, and discovers each
/// `<svg class="lane-frames">` lane with its own scale and controls.
pub(crate) const MULTI_LANE_VIEWER_JS: &str = r#"
"use strict";
var lanes = [];
var initialized = false;
var detailsEl, searchEl, matchedEl, unzoomAllEl, themeEl;
var currentSearch = null;
var searchPattern = null;
var measureCtx = null;

function init() {
    if (initialized) return;
    var elements = document.getElementsByClassName("lane-frames");
    if (!elements || !elements.length) return;
    initialized = true;
    detailsEl = document.getElementById("details");
    searchEl = document.getElementById("search");
    matchedEl = document.getElementById("matched");
    unzoomAllEl = document.getElementById("unzoom");
    themeEl = document.getElementById("theme-toggle");
    measureCtx = makeMeasurer();
    for (var i = 0; i < elements.length; i++) initLane(elements[i], i);
    if (searchEl) {
        searchEl.addEventListener("click", toggleSearch);
        activateOnKey(searchEl, toggleSearch);
    }
    if (unzoomAllEl) {
        setControlDisabled(unzoomAllEl, true);
        unzoomAllEl.addEventListener("click", resetAllLanes);
        activateOnKey(unzoomAllEl, resetAllLanes);
    }
    if (themeEl) {
        themeEl.addEventListener("click", toggleTheme);
        activateOnKey(themeEl, toggleTheme);
    }
    window.addEventListener("keydown", onKeyDown);
}

function setControlDisabled(el, disabled) {
    if (!el) return;
    if (disabled) {
        el.classList.add("control-disabled");
        el.setAttribute("aria-disabled", "true");
    } else {
        el.classList.remove("control-disabled");
        el.setAttribute("aria-disabled", "false");
    }
}

function resetAllLanes() {
    for (var i = 0; i < lanes.length; i++) resetLaneZoom(lanes[i]);
}

function syncGlobalReset() {
    var anyZoomed = false;
    for (var i = 0; i < lanes.length; i++) {
        if (lanes[i].zoomed) { anyZoomed = true; break; }
    }
    setControlDisabled(unzoomAllEl, !anyZoomed);
}

function initLane(element, index) {
    var laneId = element.getAttribute("data-lane-id") || ("lane-" + index);
    var width = 0;
    if (element.getBoundingClientRect) width = element.getBoundingClientRect().width;
    if (!isFinite(width) || width <= 0) width = parseFloat(element.getAttribute("width"));
    if (!isFinite(width) || width <= 0) width = 1180;
    var lane = {
        id: laneId,
        el: element,
        scope: element.getAttribute("data-scope") || laneId,
        unit: element.getAttribute("data-unit") || "",
        countName: element.getAttribute("data-count-name") || element.getAttribute("data-unit") || "samples",
        total: parseFloat(element.getAttribute("total_samples")) || 0,
        width: width,
        frames: [],
        unzoomEl: document.getElementById("unzoom-" + laneId),
        matchedEl: document.getElementById("matched-" + laneId),
        detailsEl: document.getElementById("details-" + laneId),
        zoomed: false,
        zoomStart: 0,
        zoomWidth: parseFloat(element.getAttribute("total_samples")) || 0,
        zoomY: 0,
        inverted: false,
        activeFrame: null,
        summaryText: ""
    };
    var groups = element.children;
    for (var i = 0; i < groups.length; i++) {
        var g = groups[i];
        if (String(g.tagName).toLowerCase() !== "g") continue;
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        lane.frames.push(g);
        g.setAttribute("data-orig-x", rect.getAttribute("x") || "0");
        g.setAttribute("data-orig-w", rect.getAttribute("width") || "0");
        g.setAttribute("data-orig-rx", rect.getAttribute("rx") || "");
        g.setAttribute("data-orig-fill", rect.getAttribute("fill") || "");
        var label = labelText(g);
        if (label) g.setAttribute("data-orig-tx", label.getAttribute("x") || "0");
        bindLaneFrame(lane, g);
    }
    lane.inverted = detectInverted(lane);
    for (var j = 0; j < lane.frames.length; j++) {
        var frame = lane.frames[j];
        var frameRect = frame.getElementsByTagName("rect")[0];
        updateFrameText(frame, parseFloat(frameRect.getAttribute("x")) || 0, parseFloat(frameRect.getAttribute("width")) || 0, true);
        frame.setAttribute("tabindex", j === 0 ? "0" : "-1");
    }
    if (lane.frames.length) {
        lane.activeFrame = lane.frames[0];
        inspectFrame(lane, lane.frames.length > 1 ? lane.frames[1] : lane.frames[0]);
    }
    if (lane.unzoomEl) {
        setControlDisabled(lane.unzoomEl, true);
        (function(activeLane) {
            activeLane.unzoomEl.addEventListener("click", function() { resetLaneZoom(activeLane); });
            activateOnKey(activeLane.unzoomEl, function() { resetLaneZoom(activeLane); });
        })(lane);
    }
    lanes.push(lane);
}

function detectInverted(lane) {
    var rootY = null;
    var minY = Infinity;
    var maxY = -Infinity;
    for (var i = 0; i < lane.frames.length; i++) {
        var g = lane.frames[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        var y = parseFloat(rect.getAttribute("y")) || 0;
        if (y < minY) minY = y;
        if (y > maxY) maxY = y;
        if (rootY === null && (hasClass(g, "base") || frameName(g) === "all")) rootY = y;
    }
    if (rootY === null) return false;
    return Math.abs(rootY - minY) < Math.abs(rootY - maxY);
}

function bindLaneFrame(lane, g) {
    g.addEventListener("mouseenter", function() { inspectFrame(lane, g); });
    g.addEventListener("mouseleave", function() { clearDetails(lane); });
    g.addEventListener("focus", function() { setActiveFrame(lane, g); inspectFrame(lane, g); });
    g.addEventListener("blur", function() { clearDetails(lane); });
    g.addEventListener("click", function(evt) { evt.preventDefault(); zoomFrame(lane, g); });
    g.addEventListener("keydown", function(evt) { onFrameKeyDown(lane, evt); });
}

function hasClass(element, name) {
    return (" " + (element.getAttribute("class") || "") + " ").indexOf(" " + name + " ") >= 0;
}

function frameTitle(g) {
    var title = g.getElementsByTagName("title")[0];
    return title ? (title.textContent || "") : "";
}

function frameName(g) {
    var title = frameTitle(g);
    var idx = title.lastIndexOf(" (");
    if (idx >= 0) return title.slice(0, idx);
    var aria = g.getAttribute("aria-label");
    if (aria) {
        var cut = aria.indexOf(", inclusive ");
        return cut >= 0 ? aria.slice(0, cut) : aria;
    }
    return title;
}

function labelText(g) {
    var texts = g.getElementsByTagName("text");
    for (var i = 0; i < texts.length; i++) {
        if (!hasClass(texts[i], "pc")) return texts[i];
    }
    return null;
}

function percentText(g) {
    var texts = g.getElementsByTagName("text");
    for (var i = 0; i < texts.length; i++) {
        if (hasClass(texts[i], "pc")) return texts[i];
    }
    return null;
}

function makeMeasurer() {
    try {
        var canvas = document.createElementNS
            ? document.createElementNS("http://www.w3.org/1999/xhtml", "canvas")
            : (document.createElement ? document.createElement("canvas") : null);
        if (!canvas || !canvas.getContext) return null;
        var ctx = canvas.getContext("2d");
        if (!ctx) return null;
        ctx.font = "500 " + fontsize + "px ui-monospace, 'SFMono-Regular', Menlo, Consolas, monospace";
        return ctx;
    } catch (err) {
        return null;
    }
}

function textWidth(value) {
    if (measureCtx && measureCtx.measureText) return measureCtx.measureText(value).width;
    return value.length * fontsize * fontwidth;
}

function fitLabel(name, available) {
    if (!(available >= 21)) return "";
    if (textWidth(name) <= available) return name;
    if (name.indexOf("task ") === 0) {
        var suffix = name.slice(5);
        if (suffix) {
            var shortened = "\u2026" + suffix;
            if (textWidth(shortened) <= available) return shortened;
            return "";
        }
    }
    var chars = typeof Array.from === "function" ? Array.from(name) : name.split("");
    while (chars.length > 2) {
        chars.pop();
        var candidate = chars.join("") + "\u2026";
        if (textWidth(candidate) <= available) return candidate;
    }
    return "";
}

function fgAttr(rect, localName) {
    var value = rect.getAttribute("fg:" + localName);
    if (value !== null && value !== "") return value;
    if (rect.getAttributeNS) {
        return rect.getAttributeNS("http://github.com/jonhoo/inferno", localName);
    }
    return null;
}

function updateFrameText(g, rectX, rectWidth, keepX) {
    var label = fitLabel(frameName(g), rectWidth - 14);
    var text = labelText(g);
    if (!text) {
        if (!label || !document.createElementNS) return;
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) return;
        var ry = parseFloat(rect.getAttribute("y")) || 0;
        var rh = parseFloat(rect.getAttribute("height")) || 22.5;
        text = document.createElementNS("http://www.w3.org/2000/svg", "text");
        text.setAttribute("y", (ry + rh * 0.5 + fontsize * 0.34).toFixed(1));
        g.appendChild(text);
    }
    text.textContent = label;
    var textX = rectX + 7;
    if (keepX) {
        var original = parseFloat(g.getAttribute("data-orig-tx"));
        if (isFinite(original)) textX = original;
    }
    text.setAttribute("x", textX.toFixed(2));
    var pc = percentText(g);
    if (pc) {
        var labelWidth = textWidth(label);
        var show = rectWidth > 150 && rectWidth > labelWidth + 83;
        pc.setAttribute("visibility", show ? "visible" : "hidden");
        if (show) pc.setAttribute("x", (rectX + rectWidth - 8).toFixed(2));
    }
}

function formatCount(value) {
    if (!isFinite(value)) return "0";
    try {
        return value.toLocaleString("en-US");
    } catch (err) {
        return String(value);
    }
}

function setTextById(id, value) {
    var node = document.getElementById(id);
    if (node) node.textContent = value;
}

function inspectFrame(lane, g) {
    if (!g) return;
    var rect = g.getElementsByTagName("rect")[0];
    if (!rect) return;
    var name = frameName(g);
    var inclusive = parseFloat(fgAttr(rect, "w"));
    if (!isFinite(inclusive)) inclusive = 0;
    var selfValue = parseFloat(g.getAttribute("data-self"));
    if (!isFinite(selfValue)) selfValue = 0;
    var total = lane.total > 0 ? lane.total : 1;
    var inclusivePct = (100 * inclusive / total).toFixed(2) + "%";
    var selfPct = (100 * selfValue / total).toFixed(2) + "%";
    var incCount = formatCount(inclusive) + " " + lane.countName;
    var selfCount = formatCount(selfValue) + " " + lane.countName;
    var text = name + " \u00b7 inclusive " + incCount + " (" + inclusivePct + ") \u00b7 self " + selfCount + " (" + selfPct + ")";
    setTextById("details-name-" + lane.id, name);
    setTextById("details-inc-val-" + lane.id, incCount);
    setTextById("details-inc-pct-" + lane.id, inclusivePct);
    setTextById("details-self-val-" + lane.id, selfCount);
    setTextById("details-self-pct-" + lane.id, selfPct);
    if (lane.detailsEl) lane.detailsEl.textContent = text;
    if (detailsEl) detailsEl.textContent = text;
}

function clearDetails(lane) {
    inspectFrame(lane, lane.activeFrame || (lane.frames.length > 1 ? lane.frames[1] : lane.frames[0]));
}

function setActiveFrame(lane, g) {
    if (lane.activeFrame && lane.activeFrame !== g) lane.activeFrame.setAttribute("tabindex", "-1");
    lane.activeFrame = g;
    if (g) g.setAttribute("tabindex", "0");
}

function visibleLaneFrames(lane) {
    var result = [];
    for (var i = 0; i < lane.frames.length; i++) {
        if (!hasClass(lane.frames[i], "hide")) result.push(lane.frames[i]);
    }
    return result;
}

function laneWidth(lane) {
    return lane.width > 0 ? lane.width : 1180;
}

function zoomFrame(lane, g) {
    var rect = g.getElementsByTagName("rect")[0];
    if (!rect) return;
    var zStart = parseFloat(fgAttr(rect, "x"));
    var zWidth = parseFloat(fgAttr(rect, "w"));
    var zY = parseFloat(rect.getAttribute("y")) || 0;
    if (!isFinite(zStart) || !isFinite(zWidth) || zWidth <= 0) return;
    if (lane.zoomed && zStart === lane.zoomStart && zWidth === lane.zoomWidth) { resetLaneZoom(lane); return; }
    if (zStart <= 0 && zWidth >= lane.total) { resetLaneZoom(lane); return; }
    lane.zoomed = true;
    lane.zoomStart = zStart;
    lane.zoomWidth = zWidth;
    lane.zoomY = zY;
    layoutLaneZoom(lane);
    if (lane.unzoomEl) setControlDisabled(lane.unzoomEl, false);
    syncGlobalReset();
    afterLaneLayout(lane);
    if (g.focus) g.focus();
}

function layoutLaneZoom(lane) {
    var width = laneWidth(lane);
    if (!(lane.zoomWidth > 0)) return;
    var zEnd = lane.zoomStart + lane.zoomWidth;
    for (var i = 0; i < lane.frames.length; i++) {
        var g = lane.frames[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        var x = parseFloat(fgAttr(rect, "x"));
        var w = parseFloat(fgAttr(rect, "w"));
        var y = parseFloat(rect.getAttribute("y")) || 0;
        if (!isFinite(x) || !isFinite(w) || w <= 0) continue;
        var end = x + w;
        g.classList.remove("hide", "parent", "ancestor");
        if (end <= lane.zoomStart || x >= zEnd) { g.classList.add("hide"); continue; }
        var isAncestor = (lane.inverted ? y < lane.zoomY : y > lane.zoomY) && x <= lane.zoomStart && end >= zEnd;
        var left, span;
        if (isAncestor) {
            left = 0;
            span = width;
            g.classList.add("parent");
            g.classList.add("ancestor");
        } else {
            left = width * Math.max(0, x - lane.zoomStart) / lane.zoomWidth;
            var right = width * Math.min(lane.zoomWidth, end - lane.zoomStart) / lane.zoomWidth;
            span = Math.max(0, right - left);
        }
        var gap = Math.min(1.3, span * 0.14);
        var radius = Math.min(3.0, span * 0.15);
        var rectX = left + gap / 2;
        var rectWidth = Math.max(0.1, span - gap);
        rect.setAttribute("x", rectX.toFixed(4));
        rect.setAttribute("width", rectWidth.toFixed(4));
        rect.setAttribute("rx", radius.toFixed(4));
        updateFrameText(g, rectX, rectWidth, false);
    }
}

function restoreLane(lane) {
    for (var i = 0; i < lane.frames.length; i++) {
        var g = lane.frames[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        g.classList.remove("hide", "parent", "ancestor");
        rect.setAttribute("x", g.getAttribute("data-orig-x") || "0");
        rect.setAttribute("width", g.getAttribute("data-orig-w") || "0");
        var rx = g.getAttribute("data-orig-rx");
        if (rx) rect.setAttribute("rx", rx); else rect.removeAttribute("rx");
        updateFrameText(g, parseFloat(rect.getAttribute("x")) || 0, parseFloat(rect.getAttribute("width")) || 0, true);
    }
}

function resetLaneZoom(lane) {
    lane.zoomed = false;
    lane.zoomStart = 0;
    lane.zoomWidth = lane.total;
    lane.zoomY = 0;
    restoreLane(lane);
    if (lane.unzoomEl) setControlDisabled(lane.unzoomEl, true);
    syncGlobalReset();
    afterLaneLayout(lane);
}

function afterLaneLayout(lane) {
    if (!lane.activeFrame || hasClass(lane.activeFrame, "hide")) {
        var visible = visibleLaneFrames(lane);
        setActiveFrame(lane, visible.length ? visible[0] : null);
    }
    if (currentSearch !== null && searchPattern) {
        searchLane(lane, searchPattern);
        refreshGlobalSummary();
    }
}

function onKeyDown(evt) {
    var key = evt.key;
    if (key === "/" || (key === "f" && (evt.ctrlKey || evt.metaKey))) {
        evt.preventDefault();
        promptSearch();
    } else if (key === "Escape") {
        if (currentSearch !== null) clearSearch();
        else {
            for (var i = 0; i < lanes.length; i++) resetLaneZoom(lanes[i]);
        }
    }
}

function onFrameKeyDown(lane, evt) {
    var g = evt.currentTarget;
    var key = evt.key;
    if (key === "Enter" || key === " " || key === "Spacebar") {
        evt.preventDefault();
        zoomFrame(lane, g);
        return;
    }
    if (key === "ArrowUp" || key === "ArrowDown") {
        evt.preventDefault();
        focusLaneFrame(lane, verticalLaneNeighbor(lane, g, key === "ArrowUp" ? -1 : 1));
        return;
    }
    if (key === "ArrowRight" || key === "ArrowLeft" || key === "Home" || key === "End") {
        evt.preventDefault();
        var visible = visibleLaneFrames(lane);
        var next = null;
        if (key === "Home") next = visible[0];
        else if (key === "End") next = visible[visible.length - 1];
        else {
            var index = visible.indexOf(g);
            next = visible[index + (key === "ArrowRight" ? 1 : -1)];
        }
        focusLaneFrame(lane, next);
    }
}

function focusLaneFrame(lane, g) {
    if (!g) return;
    setActiveFrame(lane, g);
    if (g.focus) g.focus();
}

function verticalLaneNeighbor(lane, g, direction) {
    var rect = g.getElementsByTagName("rect")[0];
    if (!rect) return null;
    var x = parseFloat(rect.getAttribute("x")) || 0;
    var w = parseFloat(rect.getAttribute("width")) || 0;
    var y = parseFloat(rect.getAttribute("y")) || 0;
    var visible = visibleLaneFrames(lane);
    var rows = [];
    for (var i = 0; i < visible.length; i++) {
        var rowRect = visible[i].getElementsByTagName("rect")[0];
        if (!rowRect) continue;
        var rowY = parseFloat(rowRect.getAttribute("y")) || 0;
        if (rows.indexOf(rowY) < 0) rows.push(rowY);
    }
    rows.sort(function(a, b) { return a - b; });
    var index = rows.indexOf(y);
    if (index < 0) return null;
    var target = rows[index + direction];
    if (typeof target === "undefined") return null;
    var best = null;
    var bestOverlap = 0;
    for (var j = 0; j < visible.length; j++) {
        var candidate = visible[j];
        var candidateRect = candidate.getElementsByTagName("rect")[0];
        if (!candidateRect) continue;
        if ((parseFloat(candidateRect.getAttribute("y")) || 0) !== target) continue;
        var cx = parseFloat(candidateRect.getAttribute("x")) || 0;
        var cw = parseFloat(candidateRect.getAttribute("width")) || 0;
        var overlap = Math.min(x + w, cx + cw) - Math.max(x, cx);
        if (overlap > bestOverlap) { bestOverlap = overlap; best = candidate; }
    }
    return best;
}

function activateOnKey(element, action) {
    element.addEventListener("keydown", function(evt) {
        if (evt.key === "Enter" || evt.key === " ") {
            evt.preventDefault();
            action();
        }
    });
}

function toggleTheme() {
    var root = document.documentElement;
    var dark;
    if (root.classList.contains("dark")) dark = true;
    else if (root.classList.contains("light")) dark = false;
    else dark = !!(window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches);
    if (dark) {
        root.classList.remove("dark");
        root.classList.add("light");
    } else {
        root.classList.remove("light");
        root.classList.add("dark");
    }
}

function toggleSearch() {
    if (currentSearch !== null) clearSearch();
    else promptSearch();
}

function promptSearch() {
    var term = prompt("Enter a search term (regexp allowed)", currentSearch || "");
    if (term === null || term === "") { clearSearch(); return; }
    applySearch(term);
}

function setSearchLabel(value) {
    if (!searchEl) return;
    var texts = searchEl.getElementsByTagName("text");
    for (var i = 0; i < texts.length; i++) {
        if (hasClass(texts[i], "search-placeholder")) {
            texts[i].textContent = value;
            return;
        }
    }
    var label = texts[0] || searchEl;
    label.textContent = value;
}

function clearHighlights() {
    for (var l = 0; l < lanes.length; l++) {
        var lane = lanes[l];
        for (var i = 0; i < lane.frames.length; i++) {
            lane.frames[i].classList.remove("found");
        }
    }
}

function clearSearch() {
    currentSearch = null;
    searchPattern = null;
    clearHighlights();
    for (var l = 0; l < lanes.length; l++) {
        lanes[l].summaryText = "";
        if (lanes[l].matchedEl) {
            lanes[l].matchedEl.textContent = "";
            lanes[l].matchedEl.classList.remove("error");
        }
    }
    setSearchLabel("Search frames");
    if (searchEl) searchEl.classList.remove("show");
    if (matchedEl) { matchedEl.textContent = lanes.length + " lanes"; matchedEl.classList.remove("error"); }
}

function applySearch(term) {
    var pattern;
    try {
        pattern = new RegExp(term, "i");
    } catch (err) {
        currentSearch = term;
        searchPattern = null;
        clearHighlights();
        setSearchLabel(term);
        if (searchEl) searchEl.classList.remove("show");
        for (var l = 0; l < lanes.length; l++) {
            lanes[l].summaryText = "";
            if (lanes[l].matchedEl) {
                lanes[l].matchedEl.textContent = "Invalid regular expression";
                lanes[l].matchedEl.classList.add("error");
            }
        }
        if (matchedEl) {
            matchedEl.textContent = "Invalid regular expression";
            matchedEl.classList.add("error");
        }
        return;
    }
    currentSearch = term;
    searchPattern = pattern;
    for (var l = 0; l < lanes.length; l++) searchLane(lanes[l], pattern);
    setSearchLabel(term);
    if (searchEl) searchEl.classList.add("show");
    refreshGlobalSummary();
}

function searchLane(lane, pattern) {
    var intervals = [];
    var count = 0;
    for (var i = 0; i < lane.frames.length; i++) {
        var g = lane.frames[i];
        var rect = g.getElementsByTagName("rect")[0];
        if (!rect) continue;
        var name = frameName(g);
        var matches = !hasClass(g, "hide") && name !== "all" && pattern.test(name);
        if (matches) g.classList.add("found"); else g.classList.remove("found");
        if (matches) {
            count += 1;
            var sx = parseFloat(rect.getAttribute("x")) || 0;
            var sw = parseFloat(rect.getAttribute("width")) || 0;
            if (sw > 0) intervals.push([sx, sx + sw]);
        }
    }
    var coveredPct = unionPercent(intervals, laneWidth(lane));
    var text = count + " " + (count === 1 ? "match" : "matches") + " \u00b7 " + coveredPct.toFixed(1) + "%";
    lane.summaryText = text;
    if (lane.matchedEl) {
        lane.matchedEl.classList.remove("error");
        lane.matchedEl.textContent = text;
    }
}

function refreshGlobalSummary() {
    var summary = [];
    for (var l = 0; l < lanes.length; l++) {
        if (lanes[l].summaryText) summary.push(lanes[l].scope + " " + lanes[l].summaryText);
    }
    if (matchedEl) {
        matchedEl.classList.remove("error");
        matchedEl.textContent = summary.join(" | ");
    }
}

function unionPercent(intervals, width) {
    intervals.sort(function(a, b) { return a[0] - b[0]; });
    var covered = 0;
    var previousEnd = -1;
    for (var i = 0; i < intervals.length; i++) {
        var start = Math.max(intervals[i][0], previousEnd);
        if (intervals[i][1] > start) {
            covered += intervals[i][1] - start;
            previousEnd = intervals[i][1];
        }
    }
    if (!(width > 0)) return 0;
    return Math.min(100, 100 * covered / width);
}
if (typeof document !== "undefined" && document.readyState && document.readyState !== "loading") {
    init();
} else if (typeof document !== "undefined" && document.addEventListener) {
    document.addEventListener("DOMContentLoaded", init);
}
"#;

#[cfg(test)]
mod tests {
    const SHARED_FEATURES: &[&str] = &[
        "\"use strict\";",
        "matchMedia",
        "Invalid regular expression",
        "\\u2026",
        "task ",
        "ArrowLeft",
        "ArrowRight",
        "ArrowUp",
        "ArrowDown",
        "Home",
        "End",
        "Escape",
        "data-self",
        "fg:",
        "getAttributeNS",
        "DOMContentLoaded",
        "total_samples",
        "theme-toggle",
    ];

    fn assert_contains_all(haystack: &str, needles: &[&str]) {
        for needle in needles {
            assert!(
                haystack.contains(needle),
                "viewer script is missing {needle:?}"
            );
        }
    }

    #[test]
    fn viewer_scripts_avoid_cdata_terminator() {
        assert!(!super::SINGLE_LANE_VIEWER_JS.contains("]]>"));
        assert!(!super::MULTI_LANE_VIEWER_JS.contains("]]>"));
    }

    #[test]
    fn viewer_scripts_share_wave_one_features() {
        assert_contains_all(super::SINGLE_LANE_VIEWER_JS, SHARED_FEATURES);
        assert_contains_all(super::MULTI_LANE_VIEWER_JS, SHARED_FEATURES);
    }

    #[test]
    fn single_lane_viewer_targets_frames_svg() {
        assert!(super::SINGLE_LANE_VIEWER_JS.contains("getElementById(\"frames\")"));
        assert!(super::SINGLE_LANE_VIEWER_JS.contains("getElementById(\"unzoom\")"));
        assert!(super::SINGLE_LANE_VIEWER_JS.contains("getElementById(\"matched\")"));
    }

    #[test]
    fn multi_lane_viewer_targets_lane_scoped_elements() {
        assert!(super::MULTI_LANE_VIEWER_JS.contains("getElementsByClassName(\"lane-frames\")"));
        assert!(super::MULTI_LANE_VIEWER_JS.contains("unzoom-"));
        assert!(super::MULTI_LANE_VIEWER_JS.contains("matched-"));
        assert!(super::MULTI_LANE_VIEWER_JS.contains("details-"));
    }
}
