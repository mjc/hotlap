//! Validity, determinism and round-trip checks for the shared WASM controls.
//!
//! Every other WASM module test includes `tests/support/wasm_controls.rs`; this
//! test proves that the shared fixtures are well formed and byte-stable first.

#[path = "support/wasm_controls.rs"]
mod wasm_controls;

use std::time::{Duration, Instant};

use serde_json::Value;
use wasm_controls::*;

/// Every shared fixture, as bytes, with a stable name for golden digests.
fn all_fixtures() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("wasm-control", wasm_control_module()),
        ("wasm-name", wasm_module_with_name_section()),
        ("wasm-dwarf", wasm_module_with_dwarf()),
        ("wasm-stripped", wasm_module_stripped()),
        ("wasm-memory-grow", wasm_module_memory_grow()),
        ("perf-map", perf_map_text(WASM_MAPPINGS).into_bytes()),
        ("jit-dump", jit_dump_bytes()),
        ("cpuprofile", chrome_cpu_profile_json().into_bytes()),
        ("chrome-trace", chrome_trace_json().into_bytes()),
        ("firefox-profile", firefox_profile_json().into_bytes()),
        ("mixed-folded", mixed_folded_lines().into_bytes()),
        ("control-catalog", control_catalog_report().into_bytes()),
    ]
}

/// BLAKE3 digests of [`all_fixtures`]. Update only for an intentional change.
const FIXTURE_DIGESTS: &[(&str, &str)] = &[
    (
        "wasm-control",
        "5aea87c0132092c3ac16b8b86ad93d3e692e2efe62104e8dbab9bcb1bc84daf1",
    ),
    (
        "wasm-name",
        "14dcfc41957420650f4385efecf90a215651c68ca3602fcca112dcbeca9e0f70",
    ),
    (
        "wasm-dwarf",
        "e966dec622098b87a1689671e3ca4eb8bddb30fe112211b5f04a4cea7fc5cd47",
    ),
    (
        "wasm-stripped",
        "3d31658b821ab3ed79d87d966c3319c5f4f4e7066bce0d20caa7a321b7fb2ba0",
    ),
    (
        "wasm-memory-grow",
        "a7985c4167f9aa0edb6fd3584d192891560b9184e32ed43496d0a0fd630ac41c",
    ),
    (
        "perf-map",
        "e76c89d95b918252973d831c24ba26ba769bb561968b647f177c69fd8e94a414",
    ),
    (
        "jit-dump",
        "c322502d07fe04ccaae584ed5c6367937aa65f9488b2f014753b80bac42a4b7f",
    ),
    (
        "cpuprofile",
        "8e84040e6a71966d5480b71aaefb8328de66c0e539b7e96c8267376079a8a578",
    ),
    (
        "chrome-trace",
        "9cd22c8f76a20e0046538851482b6a48de9cbb995b9a0d622b883bce59e5d21a",
    ),
    (
        "firefox-profile",
        "bd3a2258eac5643c3115c4b9e61d0f0396fd608b140e0cf43d17cff769cbc6e3",
    ),
    (
        "mixed-folded",
        "b7159d51c1e84ec32ed541cdebfd59d1cc391fbf9a0a370332e4157c55ffc7b3",
    ),
    (
        "control-catalog",
        "610f9fd87540107dad9839a23996a3dc7ab3c203eff1a04ff15103ec0fa520f8",
    ),
];

#[test]
fn fixtures_are_deterministic() {
    assert_eq!(all_fixtures(), all_fixtures());
    assert_eq!(
        memory_grow_scenario(ALLOC_ROUNDS),
        memory_grow_scenario(ALLOC_ROUNDS)
    );
    assert_eq!(
        mixed_transition_log(2),
        mixed_transition_log(2),
        "host and guest transitions must be stable"
    );
}

#[test]
fn fixtures_match_golden_digests() {
    assert_eq!(
        FIXTURE_DIGESTS.len(),
        all_fixtures().len(),
        "golden table must cover every fixture"
    );
    let mut mismatches = Vec::new();
    for (name, bytes) in all_fixtures() {
        let digest = blake3::hash(&bytes).to_hex();
        let expected = FIXTURE_DIGESTS
            .iter()
            .find(|(fixture, _)| *fixture == name)
            .unwrap_or_else(|| panic!("missing golden for {name}"))
            .1;
        if digest.as_str() != expected {
            mismatches.push(format!("    (\"{name}\", \"{digest}\"),"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "fixture digests changed:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn wasm_modules_have_valid_section_layouts() {
    for module in [
        wasm_control_module(),
        wasm_module_with_name_section(),
        wasm_module_with_dwarf(),
        wasm_module_stripped(),
        wasm_module_memory_grow(),
    ] {
        let sections = wasm_sections(&module);
        assert!(!sections.is_empty());
        for pair in sections.windows(2) {
            if pair[0].id != 0 && pair[1].id != 0 {
                assert!(
                    pair[0].id < pair[1].id,
                    "non-custom sections must be ordered: {} then {}",
                    pair[0].id,
                    pair[1].id
                );
            }
        }
        let last = sections.last().expect("at least one section");
        assert_eq!(
            last.payload_offset + last.payload_len,
            module.len(),
            "sections must exactly cover the module"
        );
    }
}

#[test]
fn wasm_name_section_names_the_module_and_function() {
    let module = wasm_module_with_name_section();
    let names = wasm_names(&module)
        .unwrap_or_else(|| panic!("name section: {:?}", wasm_custom_sections(&module)));
    assert_eq!(names.module.as_deref(), Some("wasm_control"));
    assert_eq!(names.functions, [(0, "run".to_owned())]);
    assert!(wasm_names(&wasm_module_stripped()).is_none());
    assert!(wasm_names(&wasm_module_with_dwarf()).is_none());
}

#[test]
fn wasm_dwarf_sections_round_trip() {
    let dwarf = dwarf_sections();
    let summary = parse_dwarf(&dwarf);
    assert_eq!(summary.version, 4);
    assert_eq!(summary.address_size, 4);
    assert_eq!(summary.abbrev_offset, 0);
    assert!(summary.unit_length > 0);
    assert_eq!(summary.dies.len(), 2);
    assert_eq!(summary.dies[0].tag, 0x11, "compile unit");
    assert!(summary.dies[0].children);
    assert_eq!(summary.dies[0].name.as_deref(), Some("wasm_controls.rs"));
    assert_eq!(summary.dies[0].low_pc, Some(0));
    assert_eq!(summary.dies[1].tag, 0x2e, "subprogram");
    assert!(!summary.dies[1].children);
    assert_eq!(summary.dies[1].name.as_deref(), Some("run"));
    assert_eq!(summary.line_version, 4);
    assert_eq!(summary.line_opcode_base, 13);
    assert!(summary.line_ends_sequence);

    let debug_sections = wasm_custom_sections(&wasm_module_with_dwarf());
    let names: Vec<_> = debug_sections
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(
        names,
        [".debug_abbrev", ".debug_info", ".debug_line", ".debug_str"]
    );
    assert_eq!(debug_sections[1].1, dwarf.info);
}

#[test]
fn stripped_module_is_the_negative_control() {
    let stripped = wasm_module_stripped();
    assert!(is_stripped_control(&stripped));
    assert!(wasm_custom_sections(&stripped).is_empty());
    assert!(
        wasm_sections(&stripped)
            .iter()
            .all(|section| section.id != 7),
        "stripped control has no export section"
    );
    assert!(!is_stripped_control(&wasm_control_module()));
    assert!(STRIPPED_CONTROL.contains("no name section"));
}

#[test]
fn memory_grow_module_exports_memory_and_uses_the_grow_opcode() {
    let module = wasm_module_memory_grow();
    let ids: Vec<_> = wasm_sections(&module)
        .into_iter()
        .map(|section| section.id)
        .collect();
    assert_eq!(ids, [1, 3, 5, 7, 10]);
    assert!(wasm_custom_sections(&module).is_empty());
    let body = &module[module
        .windows(9)
        .position(|window| window == [0x00, 0x41, 0x01, 0x40, 0x00, 0x1a, 0x3f, 0x00, 0x0b])
        .expect("memory.grow and memory.size body")..];
    assert_eq!(body[3], 0x40, "memory.grow opcode");
    assert_eq!(body[6], 0x3f, "memory.size opcode");
    assert!(
        module.windows(4).any(|window| window == b"grow"),
        "export name is present"
    );
    assert!(
        module.windows(6).any(|window| window == b"memory"),
        "memory export name is present"
    );
}

#[test]
fn build_id_sidecar_matches_and_mismatch_does_not() {
    let module = wasm_control_module();
    let matched = build_id_sidecar(&module);
    let mismatched = mismatched_build_id_sidecar(&module);
    assert!(matched.ends_with('\n'));
    assert!(mismatched.ends_with('\n'));
    let matched = unhex(&matched).expect("matched sidecar is hex");
    let mismatched = unhex(&mismatched).expect("mismatched sidecar is hex");
    assert_eq!(matched.len(), BUILD_ID_BYTES);
    assert_eq!(mismatched.len(), BUILD_ID_BYTES);
    assert_eq!(matched, wasm_build_id(&module));
    assert_ne!(mismatched, matched);
    let differences = matched
        .iter()
        .zip(&mismatched)
        .filter(|(left, right)| left != right)
        .count();
    assert_eq!(differences, 1, "mismatch flips exactly one byte");
}

#[test]
fn perf_map_round_trips() {
    let text = perf_map_text(WASM_MAPPINGS);
    let entries = parse_perf_map(&text);
    assert_eq!(entries.len(), WASM_MAPPINGS.len());
    for (entry, mapping) in entries.iter().zip(WASM_MAPPINGS) {
        assert_eq!(entry.start, mapping.start);
        assert_eq!(entry.end, mapping.end);
        assert_eq!(entry.perms, mapping.perms);
        assert_eq!(entry.offset, mapping.offset);
        assert_eq!(entry.path, mapping.path);
    }
    for pair in entries.windows(2) {
        assert!(pair[0].end <= pair[1].start, "mappings must not overlap");
    }
    assert_eq!(perf_map_file_name(4242), "perf-4242.map");
}

#[test]
fn jit_dump_round_trips() {
    let parsed = parse_jit_dump(&jit_dump_bytes());
    assert_eq!(parsed.version, JIT_VERSION);
    assert_eq!(parsed.pid, JIT_PID);
    assert_eq!(parsed.elf_machine, JIT_ELF_MACHINE);
    assert_eq!(parsed.records.len(), 4);
    assert_eq!(
        parsed.records[0],
        JitRecord::Load {
            name: "wasm-function[7]".to_owned(),
            code_addr: JIT_CODE_ADDR,
            code_size: JIT_CODE_SIZE,
            code_index: 0,
            code_len: usize::try_from(JIT_CODE_SIZE).expect("fits"),
        }
    );
    assert!(matches!(
        &parsed.records[1],
        JitRecord::Load { name, code_index: 1, .. } if name == "wasm-function[3]"
    ));
    assert_eq!(
        parsed.records[2],
        JitRecord::Move {
            old_code_addr: JIT_CODE_ADDR,
            code_addr: JIT_CODE_ADDR + 0x200,
            code_size: JIT_CODE_SIZE,
        }
    );
    let JitRecord::DebugInfo { code_addr, entries } = &parsed.records[3] else {
        panic!("last record is debug info");
    };
    assert_eq!(*code_addr, JIT_CODE_ADDR);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].0, JIT_CODE_ADDR + 8);
    assert_eq!(entries[1].1, 2);
    assert_eq!(entries[1].3, "wasm_controls.rs");
    assert_eq!(jit_dump_file_name(4242), "jit-4242.dump");
}

#[test]
fn chrome_cpu_profile_is_well_formed() {
    let profile: Value = serde_json::from_str(&chrome_cpu_profile_json()).expect("valid JSON");
    let nodes = profile["nodes"].as_array().expect("nodes array");
    let ids: Vec<u64> = nodes
        .iter()
        .map(|node| node["id"].as_u64().expect("node id"))
        .collect();
    assert_eq!(ids, [1, 2, 3]);
    for node in nodes {
        for child in node["children"].as_array().expect("children array") {
            let child = child.as_u64().expect("child id");
            assert!(ids.contains(&child), "child {child} exists");
        }
    }
    let samples: Vec<u64> = profile["samples"]
        .as_array()
        .expect("samples")
        .iter()
        .map(|sample| sample.as_u64().expect("sample id"))
        .collect();
    assert!(samples.iter().all(|sample| ids.contains(sample)));
    let deltas = profile["timeDeltas"].as_array().expect("time deltas");
    assert_eq!(deltas.len(), samples.len());
    let elapsed =
        profile["endTime"].as_u64().expect("end") - profile["startTime"].as_u64().expect("start");
    assert!(
        elapsed
            >= deltas
                .iter()
                .map(|delta| delta.as_u64().unwrap())
                .sum::<u64>()
    );
    let wasm_frames = nodes
        .iter()
        .filter(|node| node["callFrame"]["url"] == WASM_URL)
        .count();
    assert_eq!(wasm_frames, 1);
    assert!(WASM_URL.ends_with(WASM_HASH));
}

#[test]
fn chrome_trace_has_main_worker_and_wasm_events() {
    let trace: Value = serde_json::from_str(&chrome_trace_json()).expect("valid JSON");
    assert_eq!(trace["displayTimeUnit"], "ms");
    let events = trace["traceEvents"].as_array().expect("events");
    let named_threads: Vec<(u64, &str)> = events
        .iter()
        .filter(|event| event["name"] == "thread_name")
        .map(|event| {
            (
                event["tid"].as_u64().expect("tid"),
                event["args"]["name"].as_str().expect("thread name"),
            )
        })
        .collect();
    assert_eq!(
        named_threads,
        [(1, "CrBrowserMain"), (7, "ThreadPoolForegroundWorker")]
    );
    let wasm_events: Vec<u64> = events
        .iter()
        .filter(|event| event["name"] == "v8.wasm.compiledModule")
        .map(|event| event["tid"].as_u64().expect("tid"))
        .collect();
    assert_eq!(wasm_events, [1, 7], "wasm compiles on main and worker");
    for event in events {
        if event["ph"] == "X" {
            assert!(event["dur"].as_u64().expect("duration") > 0);
        }
    }
}

#[test]
fn firefox_profile_tables_are_coherent() {
    let profile: Value = serde_json::from_str(&firefox_profile_json()).expect("valid JSON");
    let thread = &profile["threads"][0];
    let strings = thread["stringArray"].as_array().expect("strings");
    let frames = thread["frameTable"]["data"].as_array().expect("frames");
    let stacks = thread["stackTable"]["data"].as_array().expect("stacks");
    let samples = thread["samples"]["data"].as_array().expect("samples");
    let functions = thread["funcTable"]["data"].as_array().expect("funcs");

    for frame in frames {
        let location = frame[0].as_u64().expect("location");
        assert!(location < u64::try_from(strings.len()).unwrap());
        assert!(matches!(frame[1].as_str(), None | Some("wasm")));
    }
    for (index, stack) in stacks.iter().enumerate() {
        if let Some(prefix) = stack[0].as_u64() {
            assert!(prefix < u64::try_from(index).unwrap(), "prefix is earlier");
        }
        let frame = stack[1].as_u64().expect("frame");
        assert!(frame < u64::try_from(frames.len()).unwrap());
    }
    for sample in samples {
        let stack = sample[0].as_u64().expect("stack");
        assert!(stack < u64::try_from(stacks.len()).unwrap());
    }
    for function in functions {
        let name = function[0].as_u64().expect("name");
        assert!(name < u64::try_from(strings.len()).unwrap());
        assert_eq!(function[3], -1, "no resource table entries");
    }
    let wasm_frames = frames.iter().filter(|frame| frame[1] == "wasm").count();
    assert_eq!(wasm_frames, 2);
}

#[test]
fn mixed_folded_lines_keep_host_and_guest_frames() {
    let folded = mixed_folded_lines();
    let lines: Vec<_> = folded.lines().collect();
    assert_eq!(lines.len(), 4);
    for line in &lines {
        let (stack, count) = line.rsplit_once(' ').expect("stack and count");
        count.parse::<u64>().expect("numeric count");
        let frames: Vec<_> = stack.split(';').collect();
        assert!(frames.iter().all(|frame| !frame.is_empty()));
        assert!(frames.iter().any(|frame| frame.starts_with("host::")));
        assert!(
            frames
                .iter()
                .any(|frame| frame.starts_with("wasm-function["))
        );
    }
    assert!(lines[0].contains("host::callback"));
    assert!(lines[3].starts_with("host::main;host::poll;"));
}

#[test]
fn control_workloads_are_deterministic() {
    assert_eq!(
        xorshift_checksum(CONTROL_CPU_SEED, CONTROL_CPU_ROUNDS),
        CONTROL_CPU_GOLDEN
    );
    let grow = memory_grow_scenario(ALLOC_ROUNDS);
    assert_eq!(grow.retained_bytes, RETAINED_CHUNKS * RETAINED_CHUNK_BYTES);
    assert!(grow.peak_capacity >= 512);
    assert!(grow.growth_steps > 1);
    assert_eq!(inlined_generic_checksum(1), inlined_generic_checksum(1));

    let log = mixed_transition_log(2);
    assert_eq!(
        log.transitions,
        [
            "guest->host",
            "guest->host",
            "guest->host",
            "host->guest",
            "host->guest",
            "host->guest"
        ]
    );
}

#[test]
fn control_catalog_describes_every_workload() {
    let report = control_catalog_report();
    let lines: Vec<_> = report.lines().collect();
    assert_eq!(lines.len(), CONTROL_WORKLOADS.len());
    for (line, workload) in lines.iter().zip(CONTROL_WORKLOADS) {
        assert!(line.starts_with(workload.name));
        assert!(line.ends_with(&format!("(wasi: {})", workload.requires_wasi)));
    }
    assert!(
        CONTROL_WORKLOADS
            .iter()
            .any(|workload| workload.name == "wasi-poll-wait" && workload.requires_wasi)
    );
}

#[test]
fn timed_wait_actually_waits() {
    let started = Instant::now();
    timed_wait(WASI_WAIT_MILLIS);
    assert!(
        started.elapsed() >= Duration::from_millis(1),
        "a {WASI_WAIT_MILLIS} ms wait must not return immediately"
    );
}
