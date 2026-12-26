use std::fmt::Write as _;

use hotlap::backends::async_runtime::AsyncTaskSummary;
use hotlap::flamegraph::analysis::{FlamegraphProfile, parse_flamegraph};
use hotlap::flamegraph::render::{
    Direction, FlamegraphLane, RenderOptions, render_flamegraph_from_lines,
    render_flamegraph_from_str, render_multi_lane_flamegraph,
};
use roxmltree::{Document, Node, ParsingOptions};
use serde::Deserialize;

const WARM_PALETTE: [&str; 9] = [
    "#f39183", "#f7b69a", "#fb998e", "#fba363", "#ff9876", "#ffb75e", "#ffbb72", "#ffc966",
    "#ffd393",
];
const COOL_PALETTE: [&str; 9] = [
    "#83d0d3", "#86c2e8", "#88b6dc", "#90ced4", "#97d9c7", "#9bd7e9", "#a6c5e6", "#a8ddd1",
    "#b7c6ed",
];

fn parse_svg(svg: &str) -> Document<'_> {
    Document::parse_with_options(
        svg,
        ParsingOptions {
            allow_dtd: true,
            ..ParsingOptions::default()
        },
    )
    .expect("rendered SVG must be well-formed XML 1.0")
}

fn render(options: &RenderOptions, stacks: &str) -> String {
    let mut svg = Vec::new();
    render_flamegraph_from_str(options, stacks, &mut svg).expect("render single-lane flamegraph");
    String::from_utf8(svg).expect("SVG output is UTF-8")
}

fn render_lines(options: &RenderOptions, lines: &[&str]) -> String {
    let mut svg = Vec::new();
    render_flamegraph_from_lines(options, lines.iter().copied(), &mut svg)
        .expect("render flamegraph lines");
    String::from_utf8(svg).expect("SVG output is UTF-8")
}

fn render_lanes(options: &RenderOptions, lanes: &[FlamegraphLane]) -> String {
    let mut svg = Vec::new();
    render_multi_lane_flamegraph(options, lanes, &mut svg).expect("render multi-lane flamegraph");
    String::from_utf8(svg).expect("SVG output is UTF-8")
}

fn lane_fragment<'a>(svg: &'a str, id: &str) -> &'a str {
    let marker = format!("data-lane-id=\"{id}\"");
    let marker_start = svg
        .find(&marker)
        .unwrap_or_else(|| panic!("missing lane {id}"));
    let start = svg[..marker_start].rfind("<svg").expect("lane svg start");
    let end = svg[start..]
        .find("</svg>")
        .map(|offset| start + offset + "</svg>".len())
        .expect("lane svg end");
    &svg[start..end]
}

fn style_text(svg: &str) -> &str {
    let open = svg.find("<style").expect("style element");
    let content_start = open + svg[open..].find('>').expect("style start tag") + 1;
    let content_end = content_start
        + svg[content_start..]
            .find("</style>")
            .expect("style end tag");
    &svg[content_start..content_end]
}

fn find_group<'a, 'input>(doc: &'a Document<'input>, name: &str) -> Option<Node<'a, 'input>> {
    let prefix = format!("{name}, ");
    doc.descendants().find(|node| {
        node.has_tag_name("g")
            && node
                .attribute("aria-label")
                .is_some_and(|label| label.starts_with(&prefix))
    })
}

fn frame_group<'a, 'input>(doc: &'a Document<'input>, name: &str) -> Node<'a, 'input> {
    find_group(doc, name).unwrap_or_else(|| panic!("missing frame group for {name}"))
}

fn frame_rect<'a, 'input>(group: Node<'a, 'input>) -> Node<'a, 'input> {
    group
        .children()
        .find(|child| child.has_tag_name("rect"))
        .expect("frame group has a rect")
}

fn is_frame_group(node: Node<'_, '_>) -> bool {
    node.has_tag_name("g")
        && node.parent().is_some_and(|parent| {
            parent.has_tag_name("svg")
                && (parent.attribute("id") == Some("frames")
                    || parent.attribute("class") == Some("lane-frames"))
        })
}

fn fg_attr<'a>(rect: Node<'a, '_>, local_name: &str) -> Option<&'a str> {
    rect.attributes()
        .find(|attr| {
            attr.name() == local_name
                && attr.namespace() == Some("http://github.com/jonhoo/inferno")
        })
        .map(|attr| attr.value())
}

fn rect_y(group: Node<'_, '_>) -> f64 {
    frame_rect(group)
        .attribute("y")
        .expect("frame rect y")
        .parse()
        .expect("numeric frame y")
}

fn first_text<'a>(group: Node<'a, '_>) -> Option<&'a str> {
    group
        .descendants()
        .find(|node| node.has_tag_name("text"))
        .and_then(|node| node.text())
}

fn self_samples(profile: &FlamegraphProfile, name: &str) -> u64 {
    profile
        .self_samples
        .iter()
        .find(|entry| entry.name == name)
        .map_or(0, |entry| entry.samples)
}

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/nntp")
        .join(name);
    std::fs::read_to_string(path).expect("fixture is readable")
}

#[derive(Debug, Deserialize)]
struct CpuFixture {
    symbols: Vec<String>,
    // Sample count, number of frames shared with the previous row, suffix IDs.
    rows: Vec<(u64, usize, Vec<usize>)>,
}

fn expand_cpu_fixture() -> String {
    let cpu: CpuFixture = serde_json::from_str(&fixture("cpu.json")).expect("cpu fixture");
    let mut stack: Vec<&str> = Vec::new();
    let mut folded = String::new();
    for (count, shared, suffix) in cpu.rows {
        stack.truncate(shared);
        stack.extend(suffix.iter().map(|&id| cpu.symbols[id].as_str()));
        writeln!(folded, "{} {count}", stack.join(";")).expect("write folded stack");
    }
    folded
}

fn task_lane(id: &str, title: &str, folded_stacks: String) -> FlamegraphLane {
    FlamegraphLane {
        id: id.to_owned(),
        title: title.to_owned(),
        scope: id.to_owned(),
        unit: "nanoseconds".to_owned(),
        count_name: "ns".to_owned(),
        folded_stacks,
    }
}

#[test]
fn single_lane_uses_wave1_theme_typography_grid_and_rounded_24px_rows() {
    assert_eq!(RenderOptions::default().frame_height, 24);
    let svg = render(
        &RenderOptions::default(),
        "app;work;leaf 70\napp;__x64_sys_read 30\n",
    );
    let doc = parse_svg(&svg);

    let style = style_text(&svg);
    assert!(
        style.contains("prefers-color-scheme: dark") || style.contains("prefers-color-scheme:dark"),
        "missing dark color scheme in {style}"
    );
    for token in [
        ".dark",
        ".light",
        ":focus-visible",
        ".base",
        ".found",
        ".ancestor",
    ] {
        assert!(style.contains(token), "missing {token} in {style}");
    }

    assert!(svg.contains(r#"stroke-dasharray="3 4""#), "{svg}");
    assert!(
        svg.matches(r#"stroke-dasharray="3 4""#).count() >= 2,
        "expected multiple dashed gridlines"
    );
    for color in ["#ed582e", "#fa8c43", "#ffc15a"] {
        assert!(svg.contains(color), "missing logo stripe color {color}");
    }

    let root = frame_group(&doc, "all");
    assert_eq!(root.attribute("class"), Some("base"));
    let root_rect = frame_rect(root);
    assert_eq!(root_rect.attribute("height"), Some("22.5"));
    let rx: f64 = root_rect
        .attribute("rx")
        .expect("root rect rx")
        .parse()
        .expect("numeric rx");
    assert!((rx - 3.0).abs() < 1e-9, "expected rx 3.0, got {rx}");

    // The SVG stays readable without executing its viewer script: every frame
    // carries static title and aria-label text.
    assert!(
        root.children().any(|child| child.has_tag_name("title")),
        "root SVG lacks a static title"
    );
    for group in doc.descendants().filter(|node| is_frame_group(*node)) {
        assert!(
            group.children().any(|child| child.has_tag_name("title")),
            "frame without static title"
        );
        assert!(
            group.attribute("aria-label").is_some(),
            "frame without aria-label"
        );
    }

    let profile = parse_flamegraph(&svg).expect("parse rendered profile");
    assert_eq!(profile.total_samples, 100);
    assert_eq!(profile.any_syscall_samples, 30);
    assert_eq!(self_samples(&profile, "leaf"), 70);
    assert_eq!(self_samples(&profile, "__x64_sys_read"), 30);
    assert_eq!(self_samples(&profile, "app"), 0);
}

#[test]
fn truncates_labels_with_single_ellipsis_preserves_task_ids_and_leaves_tiny_unlabeled() {
    let long_name = "supercalifragilisticexpialidocious_really_long_symbol_name";
    let stacks = format!("app;{long_name} 60\napp;tiny_symbol 5\napp;filler 935\n");
    let svg = render(&RenderOptions::default(), &stacks);
    let doc = parse_svg(&svg);

    let long_label = first_text(frame_group(&doc, long_name)).unwrap_or_default();
    assert!(
        long_label.contains('\u{2026}'),
        "long label was not ellipsized: {long_label}"
    );
    assert!(
        !long_label.contains(".."),
        "long label used double dots: {long_label}"
    );

    let tiny_label = first_text(frame_group(&doc, "tiny_symbol")).unwrap_or_default();
    assert_eq!(tiny_label, "", "tiny frame should stay unlabeled");

    for label in doc
        .descendants()
        .filter(|node| node.has_tag_name("text"))
        .filter_map(|node| node.text())
    {
        assert!(!label.contains(".."), "double-dot label: {label}");
    }

    let tasks = concat!(
        "tokio;completed;src/runtime.rs:1345:30;task 27 582202369\n",
        "tokio;completed;src/runtime.rs:1345:30;task 99 9301868650\n",
    );
    let tasks_svg = render_lanes(
        &RenderOptions::default(),
        &[task_lane("tasks_busy", "Busy poll time", tasks.to_owned())],
    );
    let tasks_doc = parse_svg(&tasks_svg);
    let task_27 = first_text(frame_group(&tasks_doc, "task 27")).unwrap_or_default();
    assert!(task_27.ends_with("27"), "task id suffix lost: {task_27}");
    assert!(
        task_27 == "task 27" || task_27.contains('\u{2026}'),
        "unexpected task label: {task_27}"
    );
    let task_99 = first_text(frame_group(&tasks_doc, "task 99")).unwrap_or_default();
    assert!(task_99.ends_with("99"), "task id suffix lost: {task_99}");
    assert!(
        !task_99.contains(".."),
        "task label used double dots: {task_99}"
    );
}

#[test]
fn self_weights_are_computed_before_min_width_pruning() {
    let options = RenderOptions {
        min_width: 2.0,
        ..RenderOptions::default()
    };
    let svg = render_lines(&options, &["app;tiny 1.9", "app;work 9999.1"]);
    let doc = parse_svg(&svg);
    assert!(
        find_group(&doc, "tiny").is_none(),
        "tiny frame should be pruned from display"
    );

    let app = frame_group(&doc, "app");
    assert_eq!(app.attribute("data-self"), Some("0"));
    let label = app.attribute("aria-label").expect("app aria-label");
    assert!(
        label.contains("self 0 samples 0.00%"),
        "pruned child leaked into self weight: {label}"
    );

    let mut summary: AsyncTaskSummary =
        serde_json::from_str(&fixture("before.json")).expect("before fixture");
    summary.finalize();
    let mut per_task_scheduled = String::new();
    for task in &summary.tasks {
        if task.scheduled_ns > 0 {
            let location = task.spawn_location.as_deref().unwrap_or("unknown");
            let _ = writeln!(
                per_task_scheduled,
                "tokio;completed;{location};task {} {}",
                task.id, task.scheduled_ns
            );
        }
    }
    let scheduled_svg = render_lanes(
        &RenderOptions {
            min_width: 0.0,
            ..RenderOptions::default()
        },
        &[task_lane(
            "tasks_scheduled",
            "Scheduled queue wait",
            per_task_scheduled,
        )],
    );
    let scheduled_doc = parse_svg(&scheduled_svg);
    let smallest = scheduled_doc
        .descendants()
        .filter(|node| is_frame_group(*node))
        .find(|node| fg_attr(frame_rect(*node), "w") == Some("2814508"))
        .expect("smallest scheduled task leaf");
    assert_eq!(smallest.attribute("data-self"), Some("2814508"));
    assert!(
        smallest
            .attribute("aria-label")
            .expect("smallest task aria-label")
            .contains("2,814,508"),
        "smallest task label lost its exact weight"
    );
}

#[test]
fn preserves_inverted_layout_differentials_and_special_markers() {
    let stacks = "app;work 60\napp;read 40\n";
    let straight = render(&RenderOptions::default(), stacks);
    let inverted = render(
        &RenderOptions {
            direction: Direction::Inverted,
            ..RenderOptions::default()
        },
        stacks,
    );
    let straight_doc = parse_svg(&straight);
    let inverted_doc = parse_svg(&inverted);
    let root_y = rect_y(frame_group(&inverted_doc, "all"));
    let child_y = rect_y(frame_group(&inverted_doc, "app"));
    assert!(
        child_y > root_y,
        "inverted child {child_y} should sit below root {root_y}"
    );
    assert!(rect_y(frame_group(&straight_doc, "app")) < rect_y(frame_group(&straight_doc, "all")));
    assert_eq!(
        parse_flamegraph(&inverted).expect("parse inverted"),
        parse_flamegraph(&straight).expect("parse straight")
    );

    let lines = ["app;work 50 70", "app;read 50 30", "app;same 10 10"];
    let normal = render_lines(&RenderOptions::default(), &lines);
    let negated = render_lines(
        &RenderOptions {
            negate_differentials: true,
            ..RenderOptions::default()
        },
        &lines,
    );
    for color in ["rgb(255,100,100)", "rgb(100,100,255)", "rgb(250,250,250)"] {
        assert!(normal.contains(color), "normal differentials lack {color}");
        assert!(
            negated.contains(color),
            "negated differentials lack {color}"
        );
    }

    let markers = render(&RenderOptions::default(), "app;-- 50\napp;- 50\n");
    assert!(markers.contains("rgb(160,160,160)"), "{markers}");
    assert!(markers.contains("rgb(200,200,200)"), "{markers}");
}

#[test]
fn multi_lane_keeps_independent_titles_units_scales_palettes_and_analyzer_parity() {
    let mut summary: AsyncTaskSummary =
        serde_json::from_str(&fixture("before.json")).expect("before fixture");
    summary.finalize();
    let lanes = [
        task_lane("tasks_busy", "Busy poll time", summary.folded_busy_stacks()),
        task_lane(
            "tasks_scheduled",
            "Scheduled queue wait",
            summary.folded_scheduled_stacks(),
        ),
    ];
    let svg = render_lanes(&RenderOptions::default(), &lanes);

    for id in ["tasks_busy", "tasks_scheduled"] {
        for attribute in [
            format!(r#"data-lane-id="{id}""#),
            format!(r#"data-scope="{id}""#),
            format!(r#"id="unzoom-{id}""#),
            format!(r#"id="matched-{id}""#),
        ] {
            assert!(svg.contains(&attribute), "missing {attribute}");
        }
    }
    assert!(svg.contains(r#"data-unit="nanoseconds""#));
    assert!(svg.contains(r#"data-count-name="ns""#));
    assert!(svg.contains(r#"total_samples="9884071019""#));
    assert!(svg.contains(r#"total_samples="28322667245""#));

    let busy = lane_fragment(&svg, "tasks_busy");
    assert!(
        WARM_PALETTE.iter().any(|color| busy.contains(color)),
        "busy lane lacks the warm palette"
    );
    assert!(
        !COOL_PALETTE.iter().any(|color| busy.contains(color)),
        "busy lane used a cool palette color"
    );
    let scheduled = lane_fragment(&svg, "tasks_scheduled");
    assert!(
        COOL_PALETTE.iter().any(|color| scheduled.contains(color)),
        "scheduled lane lacks the cool palette"
    );
    assert!(
        !WARM_PALETTE.iter().any(|color| scheduled.contains(color)),
        "scheduled lane used a warm palette color"
    );

    assert_eq!(
        parse_flamegraph(lane_fragment(&svg, "tasks_busy"))
            .expect("busy lane profile")
            .total_samples,
        9_884_071_019
    );
    assert_eq!(
        parse_flamegraph(lane_fragment(&svg, "tasks_scheduled"))
            .expect("scheduled lane profile")
            .total_samples,
        28_322_667_245
    );
}

#[test]
fn escapes_xml_and_cdata_special_characters_without_breaking_dom() {
    let generic = "<T as Trait>::fmt";
    let quoted = "a&b\"c'd";
    let cdata_end = "x]]>y";
    let controlled = "bad\u{0001}\u{0008}name";
    let stacks =
        format!("app;{generic} 10\napp;{quoted} 10\napp;{cdata_end} 10\napp;{controlled} 10\n");
    let options = RenderOptions {
        title: "Title <&> \"q\" '\u{2028}\u{2029}".to_owned(),
        name_type: "Fn ]]> \"test\":\u{2028}\u{2029}".to_owned(),
        search_color: "#e600e6".to_owned(),
        ..RenderOptions::default()
    };
    let svg = render(&options, &stacks);
    let doc = parse_svg(&svg);
    assert_eq!(doc.root_element().tag_name().name(), "svg");
    assert!(svg.contains("\\u2028\\u2029"), "{svg}");

    let title = doc
        .descendants()
        .find(|node| node.has_tag_name("text") && node.attribute("id") == Some("title"))
        .and_then(|node| node.text())
        .expect("title text");
    assert_eq!(title, "Title <&> \"q\" '\u{2028}\u{2029}");

    let profile = parse_flamegraph(&svg).expect("parse escaped profile");
    for name in [generic, quoted, cdata_end, "badname"] {
        assert!(
            profile.inclusive.iter().any(|entry| entry.name == name),
            "missing recovered frame {name}"
        );
    }
}

#[test]
fn single_lane_cpu_fixture_parses_cleanly_with_exact_aria_labels() {
    let folded = expand_cpu_fixture();
    let svg = render(
        &RenderOptions {
            min_width: 0.0,
            ..RenderOptions::default()
        },
        &folded,
    );
    let doc = parse_svg(&svg);
    let profile = parse_flamegraph(&svg).expect("cpu profile");
    assert_eq!(profile.total_samples, 16_027);
    assert_eq!(self_samples(&profile, "_copy_to_iter"), 2_270);
    assert_eq!(
        profile
            .self_samples
            .iter()
            .map(|entry| entry.samples)
            .sum::<u64>(),
        16_027
    );

    let root_rect = frame_rect(frame_group(&doc, "all"));
    assert_eq!(fg_attr(root_rect, "x"), Some("0"));
    assert_eq!(fg_attr(root_rect, "w"), Some("16027"));

    for group in doc.descendants().filter(|node| is_frame_group(*node)) {
        let label = group.attribute("aria-label").expect("frame aria-label");
        assert!(label.contains("inclusive"), "missing inclusive: {label}");
        assert!(label.contains(", self "), "missing self weight: {label}");
        let title = group
            .children()
            .find(|child| child.has_tag_name("title"))
            .and_then(|node| node.text())
            .expect("frame title");
        let name = title.rsplit_once(" (").expect("title metadata").0;
        assert!(
            label.starts_with(&format!("{name}, inclusive")),
            "{label} does not describe {name}"
        );
        let rect = frame_rect(group);
        let x: u64 = fg_attr(rect, "x")
            .expect("fg:x")
            .parse()
            .expect("numeric fg:x");
        let width: u64 = fg_attr(rect, "w")
            .expect("fg:w")
            .parse()
            .expect("numeric fg:w");
        assert!(
            x.checked_add(width).is_some_and(|end| end <= 16_027),
            "frame {name} escapes total_samples: x={x} w={width}"
        );
    }
}
