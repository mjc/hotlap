use hotlap::summary::wasm_mixed::{
    UNATTRIBUTED_MODULE, WasmBoundaryKind, WasmDomainCategory, WasmDomainWeights, WasmFrameDomain,
    WasmGuestModuleWeight, WasmMixedSummary, WasmModuleDisambiguator, WasmTransitionSummary,
    analyze_mixed_wasm_folded, analyze_mixed_wasm_lines, canonical_guest_frame,
};

const MIXED: &str = "\
main;libc::memcpy;wasmtime::runtime::vm::instance::Instance::invoke 4
main;wasmtime::runtime::vm::instance::Instance::invoke;wasm_to_host_trampoline;module-a!func[0];hostcall;module-a!func[1] 6
";

fn module<'a>(summary: &'a WasmMixedSummary, module_id: &str) -> &'a WasmGuestModuleWeight {
    summary
        .guest_modules
        .iter()
        .find(|module| module.module_id == module_id)
        .unwrap_or_else(|| panic!("module {module_id} missing"))
}

fn category_weight(weights: &WasmDomainWeights, category: WasmDomainCategory) -> u64 {
    weights.get(category)
}

#[test]
fn classifies_supported_engines_hostcall_boundaries_and_conventions() {
    for (frame, expected) in [
        ("main", WasmFrameDomain::HostNative),
        ("libc::memcpy", WasmFrameDomain::HostNative),
        ("0x0000000100001234", WasmFrameDomain::HostNative),
        (
            "wasmtime::runtime::vm::instance::Instance::invoke",
            WasmFrameDomain::WasmRuntime,
        ),
        (
            "cranelift_codegen::ir::function::Function::new",
            WasmFrameDomain::WasmRuntime,
        ),
        (
            "winch_codegen::compiler::Compiler::compile",
            WasmFrameDomain::WasmRuntime,
        ),
        (
            "wasmer_vm::instance::Instance::call",
            WasmFrameDomain::WasmRuntime,
        ),
        (
            "wasmedge_c::executor::Executor::run",
            WasmFrameDomain::WasmRuntime,
        ),
        (
            "v8::internal::wasm::WasmCode::Execute",
            WasmFrameDomain::WasmRuntime,
        ),
        (
            "wasmtime_runtime::traphandlers::wasm_to_host_trampoline",
            WasmFrameDomain::HostcallTrampoline,
        ),
        (
            "wasm-function[12]",
            WasmFrameDomain::GuestWasm { module_id: None },
        ),
        (
            "wasm://wasm/abc123/wasm-function[3]",
            WasmFrameDomain::GuestWasm {
                module_id: Some("abc123".to_owned()),
            },
        ),
        ("func[7]", WasmFrameDomain::GuestWasm { module_id: None }),
        (
            "module-a!func[0]",
            WasmFrameDomain::GuestWasm {
                module_id: Some("module-a".to_owned()),
            },
        ),
        (
            "wasm[0]::function[3]",
            WasmFrameDomain::GuestWasm {
                module_id: Some("wasm[0]".to_owned()),
            },
        ),
        ("[unknown]", WasmFrameDomain::Unknown),
        ("mystery_symbol", WasmFrameDomain::Unknown),
    ] {
        assert_eq!(WasmFrameDomain::classify(frame), expected, "frame {frame}");
    }
}

#[test]
fn mixed_stack_splits_exclusive_and_inclusive_weight() {
    let summary = analyze_mixed_wasm_folded(MIXED);
    assert_eq!(summary.total_weight, 10);
    assert_eq!(summary.stacks, 2);
    assert_eq!(summary.parsed_lines, 2);
    assert_eq!(summary.malformed_lines, 0);

    assert_eq!(
        category_weight(&summary.exclusive, WasmDomainCategory::WasmRuntime),
        4
    );
    assert_eq!(
        category_weight(&summary.exclusive, WasmDomainCategory::GuestWasm),
        6
    );
    assert_eq!(
        category_weight(&summary.exclusive, WasmDomainCategory::HostNative),
        0
    );

    assert_eq!(
        category_weight(&summary.inclusive, WasmDomainCategory::HostNative),
        10
    );
    assert_eq!(
        category_weight(&summary.inclusive, WasmDomainCategory::WasmRuntime),
        10
    );
    assert_eq!(
        category_weight(&summary.inclusive, WasmDomainCategory::HostcallTrampoline),
        6
    );
    assert_eq!(
        category_weight(&summary.inclusive, WasmDomainCategory::GuestWasm),
        6
    );
    assert_eq!(summary.inclusive.total(), 32);
}

#[test]
fn identical_func_indices_from_distinct_modules_do_not_collide() {
    let summary = analyze_mixed_wasm_folded(
        "\
main;wasmtime_runtime::invoke;wasm://wasm/aaaa/wasm-function[0] 3
main;wasmtime_runtime::invoke;wasm://wasm/bbbb/wasm-function[0] 5
main;module-a!func[0];func[0] 2
",
    );

    assert_eq!(
        module(&summary, "aaaa").functions,
        vec!["aaaa!wasm-function[0]"]
    );
    assert_eq!(
        module(&summary, "bbbb").functions,
        vec!["bbbb!wasm-function[0]"]
    );
    assert_eq!(
        module(&summary, "module-a").functions,
        vec!["module-a!func[0]"]
    );
    assert_eq!(module(&summary, "module-a").guest_frames, 2);
    assert_eq!(module(&summary, "module-a").stacks, 1);
    assert_eq!(module(&summary, "module-a").inclusive_weight, 2);
    assert_eq!(module(&summary, "module-a").exclusive_weight, 2);
    assert_eq!(
        summary
            .guest_modules
            .iter()
            .map(|module| module.module_id.as_str())
            .collect::<Vec<_>>(),
        vec!["bbbb", "aaaa", "module-a"]
    );
    assert_eq!(
        summary.coverage.modules_detected,
        vec!["aaaa", "bbbb", "module-a"]
    );
    assert!(summary.coverage.guest_hooks_detected);
}

#[test]
fn same_stack_component_frames_keep_distinct_identities() {
    let summary = analyze_mixed_wasm_folded("main;component-a!func[0];component-b!func[0] 4");
    assert_eq!(
        module(&summary, "component-a").functions,
        vec!["component-a!func[0]"]
    );
    assert_eq!(
        module(&summary, "component-b").functions,
        vec!["component-b!func[0]"]
    );
    assert_ne!(
        module(&summary, "component-a").functions[0],
        module(&summary, "component-b").functions[0]
    );
    assert_eq!(module(&summary, "component-a").exclusive_weight, 0);
    assert_eq!(module(&summary, "component-b").exclusive_weight, 4);
    assert_eq!(summary.transitions.host_to_guest.crossings, 4);
}

#[test]
fn transition_detector_counts_each_boundary_once() {
    let summary = analyze_mixed_wasm_folded(&format!("{MIXED}main;module-a!func[0] 5\n"));

    assert_eq!(summary.transitions.host_to_guest.crossings, 5);
    assert_eq!(summary.transitions.host_to_guest.stacks, 1);
    assert_eq!(summary.transitions.guest_to_hostcall.crossings, 6);
    assert_eq!(summary.transitions.guest_to_hostcall.stacks, 1);
    assert_eq!(summary.transitions.hostcall_to_guest.crossings, 12);
    assert_eq!(summary.transitions.hostcall_to_guest.stacks, 1);
    assert_eq!(summary.transitions.runtime_boundaries.crossings, 16);
    assert_eq!(summary.transitions.guest_to_host.crossings, 0);
    assert_eq!(summary.transitions.hostcall_to_host.crossings, 0);
    assert_eq!(summary.transitions.other_boundaries.crossings, 0);
    assert_eq!(summary.transitions.total_crossings, 39);
    assert_eq!(summary.transitions.stacks_with_crossings, 3);

    let named = [
        WasmBoundaryKind::HostToGuest,
        WasmBoundaryKind::GuestToHostcall,
        WasmBoundaryKind::HostcallToGuest,
        WasmBoundaryKind::HostcallToHost,
        WasmBoundaryKind::GuestToHost,
        WasmBoundaryKind::Runtime,
        WasmBoundaryKind::Other,
    ]
    .into_iter()
    .map(|kind| summary.transitions.get(kind).crossings)
    .sum::<u64>();
    assert_eq!(named, summary.transitions.total_crossings);

    assert_eq!(summary.transitions.guest_side_observations, 23);
    assert_eq!(summary.transitions.host_side_observations, 39);
}

#[test]
fn embedded_engine_without_guest_hooks_reports_clean_fallback() {
    let summary = analyze_mixed_wasm_folded(
        "main;libc::malloc;wasmtime_runtime::invoke;cranelift_codegen::compile 3",
    );

    assert!(!summary.coverage.guest_hooks_detected);
    assert_eq!(summary.coverage.guest_frames, 0);
    assert_eq!(summary.coverage.guest_weight, 0);
    assert_eq!(summary.coverage.host_native_weight, 3);
    assert_eq!(summary.coverage.runtime_weight, 3);
    assert!(summary.guest_modules.is_empty());
    assert!(
        summary
            .coverage
            .notes
            .iter()
            .any(|note| note.contains("no guest profiling hooks"))
    );
    let text = summary.text();
    assert!(text.contains("coverage: guest hooks not detected"));
    assert!(text.contains("host-native 3"));
}

#[test]
fn stripped_guest_frames_are_reported_as_unsymbolized_share() {
    let summary = analyze_mixed_wasm_folded(
        "\
main;wasmtime_runtime::invoke;wasm://wasm/abc123 4
main;wasmtime_runtime::invoke;wasm-function[12] 6
",
    );

    assert!(summary.coverage.guest_hooks_detected);
    assert_eq!(summary.coverage.guest_frames, 2);
    assert_eq!(summary.coverage.guest_weight, 10);
    assert_eq!(summary.coverage.unsymbolized_guest_weight, 4);
    assert_eq!(summary.coverage.modules_detected, vec!["abc123"]);
    assert_eq!(module(&summary, "abc123").unsymbolized_frames, 1);
    assert_eq!(module(&summary, UNATTRIBUTED_MODULE).unsymbolized_frames, 0);
    assert_eq!(
        module(&summary, UNATTRIBUTED_MODULE).functions,
        vec!["<unattributed>!wasm-function[12]"]
    );
    assert!(
        summary
            .coverage
            .notes
            .iter()
            .any(|note| note.contains("without function symbols"))
    );
    assert!(summary.text().contains("unsymbolized guest 4"));
}

#[test]
fn empty_input_is_empty_and_renderable() {
    let summary = analyze_mixed_wasm_folded("");
    assert_eq!(summary.total_weight, 0);
    assert_eq!(summary.stacks, 0);
    assert_eq!(summary.parsed_lines, 0);
    assert_eq!(summary.malformed_lines, 0);
    assert_eq!(summary.exclusive, WasmDomainWeights::default());
    assert_eq!(summary.inclusive, WasmDomainWeights::default());
    assert!(summary.guest_modules.is_empty());
    assert_eq!(summary.transitions, WasmTransitionSummary::default());
    assert!(!summary.coverage.guest_hooks_detected);

    let text = summary.text();
    assert!(text.contains("weight 0"));
    assert!(text.contains("guest modules: none"));

    let json = serde_json::to_value(&summary).expect("summary serializes");
    assert_eq!(json["total_weight"], 0);
    assert_eq!(json["coverage"]["guest_hooks_detected"], false);
    assert_eq!(json["transitions"]["total_crossings"], 0);
}

#[test]
fn malformed_and_blank_lines_are_counted_without_losing_valid_stacks() {
    let summary =
        analyze_mixed_wasm_folded("\n\nnot a folded line\nmain;foo 3\nbad count x\nmain;foo 0\n");
    assert_eq!(summary.malformed_lines, 2);
    assert_eq!(summary.parsed_lines, 2);
    assert_eq!(summary.stacks, 2);
    assert_eq!(summary.total_weight, 3);
}

#[test]
fn escaped_semicolons_stay_inside_one_frame() {
    let summary = analyze_mixed_wasm_folded("main;module\\;a!func[0] 2");
    assert_eq!(summary.stacks, 1);
    assert_eq!(summary.coverage.guest_frames, 1);
    assert_eq!(summary.coverage.modules_detected, vec!["module;a"]);
    assert_eq!(
        module(&summary, "module;a").functions,
        vec!["module;a!func[0]"]
    );
}

#[test]
fn disambiguator_and_canonical_labels_are_stable() {
    assert_eq!(
        canonical_guest_frame("func[0]", Some("module-a")),
        "module-a!func[0]"
    );
    assert_ne!(
        canonical_guest_frame("func[0]", Some("module-a")),
        canonical_guest_frame("func[0]", Some("module-b"))
    );

    let mut disambiguator = WasmModuleDisambiguator::new();
    let canonical = disambiguator.canonicalize_stack(["main", "module-a!func[0]", "func[1]"]);
    assert_eq!(
        canonical,
        vec!["main", "module-a!func[0]", "module-a!func[1]"]
    );
    assert!(disambiguator.modules().contains("module-a"));
}

#[test]
fn text_and_json_render_the_same_summary() {
    let summary = analyze_mixed_wasm_folded(MIXED);
    let text = summary.text();
    assert!(text.contains("mixed host/WASM stacks: 2 folded stacks"));
    assert!(text.contains("exclusive: host-native 0"));
    assert!(text.contains("inclusive: host-native 10"));
    assert!(text.contains("guest modules:"));
    assert!(text.contains("module-a: inclusive 6"));
    assert!(text.contains("transitions: 34 crossings across 2 stacks"));
    assert!(text.contains("guest->hostcall: 6 crossings in 1 stacks"));
    assert!(text.contains("coverage: guest hooks detected"));

    let json = serde_json::to_value(&summary).expect("summary serializes");
    assert_eq!(json["exclusive"]["guest_wasm"], 6);
    assert_eq!(json["inclusive"]["host_native"], 10);
    assert_eq!(json["coverage"]["guest_hooks_detected"], true);
    assert_eq!(json["transitions"]["guest_to_hostcall"]["crossings"], 6);
    assert_eq!(json["transitions"]["guest_to_hostcall"]["stacks"], 1);
    assert_eq!(json["guest_modules"][0]["module_id"], "module-a");
}

#[test]
fn line_iterator_matches_folded_string_input() {
    let lines = MIXED.lines().collect::<Vec<_>>();
    assert_eq!(
        analyze_mixed_wasm_lines(lines),
        analyze_mixed_wasm_folded(MIXED)
    );
}
