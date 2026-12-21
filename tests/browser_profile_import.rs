use std::collections::HashMap;

use hotlap::parsers::browser_profile::{
    BrowserProfileError, BrowserProfileFormat, ResolvedWasmSite, SampleWeightKind,
    WasmFrameResolver, detect_browser_profile_format, parse_browser_profile,
    parse_browser_profile_with_resolver, parse_wasm_frame, write_browser_profile_artifacts,
};

const CPUPROFILE_WITH_WASM: &str = r#"{
  "nodes": [
    {"id": 1, "callFrame": {"functionName": "(root)", "url": "", "lineNumber": -1, "columnNumber": -1}, "children": [2, 5]},
    {"id": 2, "callFrame": {"functionName": "main", "url": "app.js", "lineNumber": 1, "columnNumber": 0}, "children": [3, 4]},
    {"id": 3, "callFrame": {"functionName": "wasm-function[7]", "url": "wasm://wasm/00abc", "lineNumber": 0, "columnNumber": 16}},
    {"id": 4, "callFrame": {"functionName": "func[9]", "url": "wasm://wasm/00abc", "lineNumber": 0, "columnNumber": 32}},
    {"id": 5, "callFrame": {"functionName": "idle", "url": "app.js", "lineNumber": 2, "columnNumber": 0}}
  ],
  "startTime": 0,
  "endTime": 1000,
  "samples": [3, 4, 5, 3],
  "timeDeltas": [100, 200, 300, 400]
}"#;

const TRACE_EVENTS: &str = r#"[
  {"ph": "M", "name": "thread_name", "pid": 1, "tid": 1, "args": {"name": "CrRendererMain"}},
  {"ph": "M", "name": "thread_name", "pid": 1, "tid": 2, "args": {"name": "Web Worker"}},
  {"ph": "X", "name": "main", "pid": 1, "tid": 1, "ts": 0, "dur": 100},
  {"ph": "X", "name": "fetch", "pid": 1, "tid": 1, "ts": 10, "dur": 40},
  {"ph": "X", "name": "workerTask", "pid": 1, "tid": 2, "ts": 0, "dur": 50},
  {"ph": "X", "name": "v8.wasm.compile", "pid": 1, "tid": 1, "ts": 200, "dur": 30},
  {"ph": "X", "name": "v8.wasm.instantiateModule", "pid": 1, "tid": 1, "ts": 240, "dur": 10}
]"#;

const FIREFOX_PROFILE: &str = r#"{
  "meta": {"interval": 1, "product": "Firefox"},
  "threads": [
    {
      "name": "GeckoMain",
      "stringTable": ["(root)", "main", "wasm-function[3]", "wasm://wasm/00ff", "workerFrame"],
      "funcTable": {
        "schema": {"name": 0, "fileName": 1},
        "data": [[1, -1], [2, 3], [4, -1]]
      },
      "frameTable": {
        "schema": {"func": 0, "line": 1, "column": 2},
        "data": [[0, 0, 0], [1, 5, 9], [2, 0, 0]]
      },
      "stackTable": {
        "schema": {"prefix": 0, "frame": 1},
        "data": [[null, 0], [0, 1], [null, 2]]
      },
      "samples": {
        "schema": {"stack": 0, "time": 1},
        "data": [[0, 0], [1, 1], [2, 3]]
      }
    },
    {
      "name": "Web Worker",
      "stringTable": ["(root)", "workerLoop"],
      "funcTable": {"schema": {"name": 0}, "data": [[1]]},
      "frameTable": {"schema": {"func": 0}, "data": [[0]]},
      "stackTable": {"schema": {"prefix": 0, "frame": 1}, "data": [[null, 0]]},
      "samples": {"schema": {"stack": 0, "time": 1}, "data": [[0, 0]]}
    }
  ]
}"#;

struct MapResolver {
    sites: HashMap<(String, u64), ResolvedWasmSite>,
}

impl MapResolver {
    fn new(entries: &[(&str, u64, &str, &str, u32)]) -> Self {
        let sites = entries
            .iter()
            .map(|(module, offset, function, file, line)| {
                (
                    ((*module).to_owned(), *offset),
                    ResolvedWasmSite {
                        module: (*module).to_owned(),
                        function_name: (*function).to_owned(),
                        source_file: Some((*file).to_owned()),
                        source_line: Some(*line),
                        bytecode_offset: *offset,
                    },
                )
            })
            .collect();
        Self { sites }
    }
}

impl WasmFrameResolver for MapResolver {
    fn resolve(&self, site: (&str, u64)) -> Option<ResolvedWasmSite> {
        self.sites.get(&(site.0.to_owned(), site.1)).cloned()
    }
}

#[test]
fn detects_all_supported_formats() {
    assert_eq!(
        detect_browser_profile_format(CPUPROFILE_WITH_WASM),
        Some(BrowserProfileFormat::ChromeCpuProfile)
    );
    assert_eq!(
        detect_browser_profile_format(TRACE_EVENTS),
        Some(BrowserProfileFormat::ChromeTrace)
    );
    assert_eq!(
        detect_browser_profile_format(&format!("{{\"traceEvents\": {TRACE_EVENTS}}}")),
        Some(BrowserProfileFormat::ChromeTrace)
    );
    assert_eq!(
        detect_browser_profile_format(FIREFOX_PROFILE),
        Some(BrowserProfileFormat::FirefoxProfiler)
    );
    assert_eq!(detect_browser_profile_format("{\"other\": true}"), None);
    assert_eq!(detect_browser_profile_format("not json"), None);
}

#[test]
fn chrome_cpuprofile_preserves_time_delta_weights_and_wasm_frames() {
    let profile = parse_browser_profile(CPUPROFILE_WITH_WASM).expect("cpuprofile");
    let summary = &profile.summary;

    assert_eq!(summary.format, BrowserProfileFormat::ChromeCpuProfile);
    assert_eq!(summary.weight_kind, SampleWeightKind::TimeMicroseconds);
    assert_eq!(summary.total_samples, 4);
    assert_eq!(summary.total_weight, 1000);
    assert_eq!(summary.wasm_samples, 3);
    assert_eq!(summary.resolved_wasm_samples, 0);
    assert_eq!(summary.unresolved_wasm_samples, 3);
    assert!((summary.unresolved_wasm_share - 0.75).abs() < f64::EPSILON);

    assert_eq!(profile.lanes.len(), 1);
    let lane = &profile.lanes[0];
    assert_eq!(lane.name, "main");
    assert_eq!(lane.samples, 4);
    assert_eq!(lane.total_weight, 1000);
    assert!(!lane.folded.contains(&"main 0".to_string()));
    assert!(
        lane.folded
            .contains(&"main;wasm://wasm/00abc:wasm-function[7]+0x10 500".to_string())
    );
    assert!(
        lane.folded
            .contains(&"main;wasm://wasm/00abc:func[9]+0x20 200".to_string())
    );
    assert!(lane.folded.contains(&"idle 300".to_string()));
    assert!(summary.text().contains("weight: time_microseconds (us)"));
}

#[test]
fn chrome_cpuprofile_uses_hit_counts_without_samples() {
    let input = r#"{
      "nodes": [
        {"id": 1, "callFrame": {"functionName": "(root)", "url": ""}, "children": [2]},
        {"id": 2, "callFrame": {"functionName": "work", "url": "app.js"}, "hitCount": 5}
      ],
      "startTime": 0,
      "endTime": 5
    }"#;
    let profile = parse_browser_profile(input).expect("hit count cpuprofile");
    assert_eq!(profile.summary.weight_kind, SampleWeightKind::Hits);
    assert_eq!(profile.summary.total_weight, 5);
    assert_eq!(profile.lanes[0].folded, vec!["work 5".to_string()]);
}

#[test]
fn resolver_replaces_matching_wasm_frames_and_updates_share() {
    let resolver = MapResolver::new(&[("00abc", 16, "hot_path", "src/lib.rs", 42)]);
    let profile =
        parse_browser_profile_with_resolver(CPUPROFILE_WITH_WASM, &resolver).expect("resolved");
    let summary = &profile.summary;

    assert_eq!(summary.wasm_samples, 3);
    assert_eq!(summary.resolved_wasm_samples, 2);
    assert_eq!(summary.unresolved_wasm_samples, 1);
    assert!((summary.unresolved_wasm_share - 0.25).abs() < f64::EPSILON);
    assert!(
        profile.lanes[0]
            .folded
            .contains(&"main;00abc:hot_path (src/lib.rs:42) 500".to_string())
    );
    assert!(
        profile.lanes[0]
            .folded
            .contains(&"main;wasm://wasm/00abc:func[9]+0x20 200".to_string())
    );
}

#[test]
fn chrome_trace_object_extracts_lanes_and_wasm_phases() {
    let input = format!("{{\"traceEvents\": {TRACE_EVENTS}}}");
    let profile = parse_browser_profile(&input).expect("trace object");
    let summary = &profile.summary;

    assert_eq!(summary.format, BrowserProfileFormat::ChromeTrace);
    assert_eq!(summary.weight_kind, SampleWeightKind::TimeMicroseconds);
    assert_eq!(summary.total_samples, 5);
    assert_eq!(summary.total_weight, 230);
    let lane_names = profile
        .lanes
        .iter()
        .map(|lane| lane.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(lane_names, vec!["main", "Web Worker"]);

    let main = profile
        .lanes
        .iter()
        .find(|lane| lane.name == "main")
        .expect("main lane");
    assert!(main.folded.contains(&"main 100".to_string()));
    assert!(main.folded.contains(&"main;fetch 40".to_string()));
    assert!(main.folded.contains(&"v8.wasm.compile 30".to_string()));
    assert!(
        main.folded
            .contains(&"v8.wasm.instantiateModule 10".to_string())
    );

    let worker = profile
        .lanes
        .iter()
        .find(|lane| lane.name == "Web Worker")
        .expect("worker lane");
    assert_eq!(worker.folded, vec!["workerTask 50".to_string()]);

    let compile = &summary.wasm_phases["v8.wasm.compile"];
    assert_eq!(compile.events, 1);
    assert_eq!(compile.total_duration_us, 30);
    assert_eq!(compile.max_duration_us, 30);
    let instantiate = &summary.wasm_phases["v8.wasm.instantiateModule"];
    assert_eq!(instantiate.events, 1);
    assert_eq!(instantiate.total_duration_us, 10);
}

#[test]
fn chrome_trace_array_wrapper_matches_object_wrapper() {
    let array = parse_browser_profile(TRACE_EVENTS).expect("trace array");
    let object = parse_browser_profile(&format!("{{\"traceEvents\": {TRACE_EVENTS}}}"))
        .expect("trace object");
    assert_eq!(array.summary.total_samples, object.summary.total_samples);
    assert_eq!(array.summary.total_weight, object.summary.total_weight);
    assert_eq!(array.summary.wasm_phases, object.summary.wasm_phases);
    assert_eq!(array.lanes, object.lanes);
}

#[test]
fn firefox_profiler_builds_stacks_from_tables() {
    let profile = parse_browser_profile(FIREFOX_PROFILE).expect("firefox profile");
    let summary = &profile.summary;

    assert_eq!(summary.format, BrowserProfileFormat::FirefoxProfiler);
    assert_eq!(summary.weight_kind, SampleWeightKind::TimeMicroseconds);
    assert_eq!(summary.total_samples, 4);
    assert_eq!(summary.total_weight, 5000);
    assert_eq!(summary.wasm_samples, 1);
    assert_eq!(summary.unresolved_wasm_samples, 1);
    assert!((summary.unresolved_wasm_share - 0.25).abs() < f64::EPSILON);

    let main = profile
        .lanes
        .iter()
        .find(|lane| lane.name == "main")
        .expect("main lane");
    assert_eq!(main.total_weight, 4000);
    assert!(main.folded.contains(&"main 1000".to_string()));
    assert!(
        main.folded
            .contains(&"main;wasm://wasm/00ff:wasm-function[3]+0x9 1000".to_string())
    );
    assert!(main.folded.contains(&"workerFrame 2000".to_string()));

    let worker = profile
        .lanes
        .iter()
        .find(|lane| lane.name == "Web Worker")
        .expect("worker lane");
    assert_eq!(worker.folded, vec!["workerLoop 1000".to_string()]);
}

#[test]
fn firefox_wasm_frames_resolve_through_the_trait() {
    let resolver = MapResolver::new(&[("00ff", 9, "decode", "src/decode.rs", 12)]);
    let profile =
        parse_browser_profile_with_resolver(FIREFOX_PROFILE, &resolver).expect("firefox resolved");
    assert_eq!(profile.summary.resolved_wasm_samples, 1);
    assert_eq!(profile.summary.unresolved_wasm_samples, 0);
    let main = profile
        .lanes
        .iter()
        .find(|lane| lane.name == "main")
        .expect("main lane");
    assert!(
        main.folded
            .contains(&"main;00ff:decode (src/decode.rs:12) 1000".to_string())
    );
}

#[test]
fn parses_wasm_frame_offsets_in_hex_and_decimal() {
    let hex = parse_wasm_frame("wasm://wasm/abc123:func[12]+0x1f").expect("hex frame");
    assert_eq!(hex.module, "abc123");
    assert_eq!(hex.function_index, Some(12));
    assert_eq!(hex.bytecode_offset, Some(31));

    let decimal =
        parse_wasm_frame("wasm://wasm/abc123:wasm-function[7]+16").expect("decimal frame");
    assert_eq!(decimal.function_index, Some(7));
    assert_eq!(decimal.bytecode_offset, Some(16));

    let bare = parse_wasm_frame("wasm://wasm/abc123").expect("bare frame");
    assert_eq!(bare.function_index, None);
    assert_eq!(bare.bytecode_offset, None);

    assert_eq!(
        parse_wasm_frame("wasm://wasm/abc123:func[3]+0x")
            .expect("bad offset")
            .bytecode_offset,
        None
    );
    assert!(parse_wasm_frame("app.js:main").is_none());
    assert!(parse_wasm_frame("wasm://wasm/").is_none());
}

#[test]
fn rejects_malformed_json_and_unknown_shapes() {
    let error = parse_browser_profile("{ not json").expect_err("malformed");
    assert!(matches!(error, BrowserProfileError::Json(_)));

    let error = parse_browser_profile("{\"hello\": 1}").expect_err("unknown shape");
    assert!(matches!(error, BrowserProfileError::UnsupportedFormat));

    let error =
        parse_browser_profile("{\"nodes\": 1, \"samples\": []}").expect_err("invalid nodes");
    assert!(matches!(error, BrowserProfileError::Invalid(_)));
}

#[test]
fn writes_standard_artifacts() {
    let profile =
        parse_browser_profile(&format!("{{\"traceEvents\": {TRACE_EVENTS}}}")).expect("trace");
    let directory = tempfile::tempdir().expect("tempdir");
    let artifacts =
        write_browser_profile_artifacts(directory.path(), &profile.summary, &profile.lanes)
            .expect("artifacts");

    assert!(artifacts.summary_json.is_file());
    assert!(artifacts.summary_txt.is_file());
    assert!(artifacts.stacks_folded.is_file());
    assert_eq!(artifacts.lane_folded.len(), 2);

    let summary_json = std::fs::read_to_string(&artifacts.summary_json).expect("summary json");
    let parsed: serde_json::Value = serde_json::from_str(&summary_json).expect("valid summary");
    assert_eq!(parsed["format"], "chrome_trace");
    assert_eq!(parsed["weight_kind"], "time_microseconds");

    let summary_txt = std::fs::read_to_string(&artifacts.summary_txt).expect("summary text");
    assert!(summary_txt.contains("format: chrome_trace"));
    assert!(summary_txt.contains("lane main:"));

    let merged = std::fs::read_to_string(&artifacts.stacks_folded).expect("merged");
    assert!(merged.contains("main;fetch 40"));
    assert!(merged.contains("workerTask 50"));

    let main_path = &artifacts.lane_folded["main"];
    let main = std::fs::read_to_string(main_path).expect("main lane");
    assert!(main.contains("main;fetch 40"));
    let worker_path = &artifacts.lane_folded["Web Worker"];
    let worker = std::fs::read_to_string(worker_path).expect("worker lane");
    assert_eq!(worker, "workerTask 50\n");
}
