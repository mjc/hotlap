use hotlap::summary::wasm_metrics::{
    AllocationSampleMeasure, HeapMeasure, HostcallKind, LinearMemoryMeasure, TimeMeasure,
    WASM_32_VIRTUAL_GUARD_BYTES, WASM_PAGE_SIZE_BYTES, WaitMeasure, WasmCompilationBreakdown,
    WasmCompileKind, WasmDisclosure, WasmMemoryBreakdown, WasmMetricError, WasmPhase,
    WasmPhaseBreakdown, WasmResourceSummary, WasmWaitBreakdown, WasmWaitKind, WasmWarning,
    classify_compiler_frame, classify_hostcall_frame, classify_phase_frame, classify_wasi_frame,
};

fn summary_with_memory(memory: WasmMemoryBreakdown) -> WasmResourceSummary {
    WasmResourceSummary::from_parts(
        WasmPhaseBreakdown::default(),
        memory,
        WasmWaitBreakdown::default(),
    )
}

fn summary_with_waits(waits: WasmWaitBreakdown) -> WasmResourceSummary {
    WasmResourceSummary::from_parts(
        WasmPhaseBreakdown::default(),
        WasmMemoryBreakdown::default(),
        waits,
    )
}

#[test]
fn cold_compile_frames_stay_out_of_steady_state_execution() {
    let mut phases = WasmPhaseBreakdown::default();
    for frame in [
        "wasmtime_cranelift::compiler::compile",
        "v8::internal::wasm::baseline_compiler::CompileLiftoff",
        "v8::internal::compiler::Turbofan",
    ] {
        let phase = classify_phase_frame(frame).expect(frame);
        assert!(matches!(phase, WasmPhase::Compilation(_)), "{frame}");
        phases.record(phase, 100);
    }

    assert_eq!(phases.compilation.cranelift, TimeMeasure::new(100, 1));
    assert_eq!(phases.compilation.liftoff, TimeMeasure::new(100, 1));
    assert_eq!(phases.compilation.turbofan, TimeMeasure::new(100, 1));
    assert_eq!(phases.startup(), TimeMeasure::new(300, 3));
    assert_eq!(phases.guest_execution, TimeMeasure::default());

    let steady = classify_phase_frame("wasm::interpreter::run").expect("steady-state frame");
    assert_eq!(steady, WasmPhase::GuestExecution);
    phases.record(steady, 1_000);

    assert_eq!(phases.startup(), TimeMeasure::new(300, 3));
    assert_eq!(phases.total(), TimeMeasure::new(1_300, 4));
    assert_eq!(classify_phase_frame("std::thread::spawn"), None);
}

#[test]
fn keeps_each_compiler_population_distinct() {
    let mut compilation = WasmCompilationBreakdown::default();
    compilation.record(WasmCompileKind::Cranelift, 120);
    compilation.record(WasmCompileKind::Cranelift, 80);
    compilation.record(WasmCompileKind::AotDeserialize, 30);
    compilation.record(WasmCompileKind::Other, 10);

    assert_eq!(compilation.cranelift, TimeMeasure::new(200, 2));
    assert_eq!(compilation.aot_deserialize, TimeMeasure::new(30, 1));
    assert_eq!(compilation.liftoff, TimeMeasure::default());
    assert_eq!(compilation.total(), TimeMeasure::new(240, 4));

    assert_eq!(
        classify_compiler_frame("winch::compiler"),
        Some(WasmCompileKind::Winch)
    );
    assert_eq!(
        classify_compiler_frame("wasmtime::module::deserialize"),
        Some(WasmCompileKind::AotDeserialize)
    );
    assert_eq!(
        classify_compiler_frame("some_wasm_compile"),
        Some(WasmCompileKind::Other)
    );
    assert_eq!(classify_compiler_frame("std::thread::spawn"), None);
}

#[test]
fn four_gib_guard_is_not_live_or_committed_memory() {
    let linear = LinearMemoryMeasure {
        virtual_guard_bytes: WASM_32_VIRTUAL_GUARD_BYTES + 2 * WASM_PAGE_SIZE_BYTES,
        committed_pages: 2,
        peak_pages: 3,
        grow_events: 2,
        table_elements: 128,
        instance_count: 1,
        ..LinearMemoryMeasure::default()
    };

    assert_eq!(linear.page_size_bytes, WASM_PAGE_SIZE_BYTES);
    assert_eq!(linear.committed_bytes(), 2 * WASM_PAGE_SIZE_BYTES);
    assert_eq!(linear.live_bytes(), linear.committed_bytes());
    assert_eq!(linear.peak_bytes(), 3 * WASM_PAGE_SIZE_BYTES);
    assert!(linear.virtual_guard_is_4gib_or_more());
    assert!(linear.guard_is_separate_from_live());
    assert_ne!(linear.live_bytes(), linear.virtual_guard_bytes);

    let memory = WasmMemoryBreakdown {
        linear_memory: linear,
        ..WasmMemoryBreakdown::default()
    };
    assert!(memory.virtual_guard_is_not_live_heap());
    let summary = summary_with_memory(memory);
    assert!(
        summary
            .warnings
            .contains(&WasmWarning::VirtualGuardNotLiveHeap {
                virtual_guard_bytes: linear.virtual_guard_bytes,
                committed_bytes: linear.committed_bytes(),
            })
    );
    assert!(
        summary
            .disclosures
            .contains(&WasmDisclosure::VirtualGuardIsReservedAddressSpace)
    );
    assert!(summary.validate().is_ok());

    // Counterexample: a small guard is not a 4 GiB reservation and must not
    // produce the virtual-guard warning.
    let small = LinearMemoryMeasure {
        virtual_guard_bytes: 1024 * 1024,
        committed_pages: 1,
        peak_pages: 1,
        ..LinearMemoryMeasure::default()
    };
    assert!(!small.virtual_guard_is_4gib_or_more());
    let small_summary = summary_with_memory(WasmMemoryBreakdown {
        linear_memory: small,
        ..WasmMemoryBreakdown::default()
    });
    assert!(
        !small_summary
            .warnings
            .iter()
            .any(|warning| matches!(warning, WasmWarning::VirtualGuardNotLiveHeap { .. }))
    );
}

#[test]
fn uses_explicit_page_size_and_rejects_invalid_page_metadata() {
    let linear = LinearMemoryMeasure {
        committed_pages: 3,
        peak_pages: 3,
        ..LinearMemoryMeasure::with_page_size(4_096)
    };
    assert_eq!(linear.page_size_bytes, 4_096);
    assert_eq!(linear.committed_bytes(), 12_288);
    assert_eq!(linear.peak_bytes(), 12_288);

    let mut summary = summary_with_memory(WasmMemoryBreakdown {
        linear_memory: linear,
        ..WasmMemoryBreakdown::default()
    });
    assert!(summary.validate().is_ok());

    summary.memory.linear_memory.page_size_bytes = 0;
    let errors = summary.validate().expect_err("zero page size");
    assert!(errors.contains(&WasmMetricError::ZeroPageSize));

    summary.memory.linear_memory.page_size_bytes = 3_000;
    let errors = summary.validate().expect_err("non-power-of-two page size");
    assert!(errors.contains(&WasmMetricError::PageSizeNotPowerOfTwo {
        page_size_bytes: 3_000,
    }));
}

#[test]
fn rejects_committed_pages_above_peak_or_guard() {
    let linear = LinearMemoryMeasure {
        virtual_guard_bytes: 1_024,
        committed_pages: 5,
        peak_pages: 3,
        ..LinearMemoryMeasure::default()
    };
    let summary = summary_with_memory(WasmMemoryBreakdown {
        linear_memory: linear,
        ..WasmMemoryBreakdown::default()
    });
    let errors = summary.validate().expect_err("inconsistent linear memory");

    assert!(errors.contains(&WasmMetricError::CommittedExceedsPeak {
        committed_pages: 5,
        peak_pages: 3,
    }));
    assert!(errors.contains(&WasmMetricError::PeakExceedsVirtualGuard {
        peak_bytes: 3 * WASM_PAGE_SIZE_BYTES,
        virtual_guard_bytes: 1_024,
    }));
    assert!(
        errors.contains(&WasmMetricError::VirtualGuardBelowCommitted {
            virtual_guard_bytes: 1_024,
            committed_bytes: 5 * WASM_PAGE_SIZE_BYTES,
        })
    );
}

#[test]
fn rejects_host_heap_peak_below_live() {
    let summary = summary_with_memory(WasmMemoryBreakdown {
        host_heap: HeapMeasure::new(100, 50, 1),
        ..WasmMemoryBreakdown::default()
    });
    let errors = summary.validate().expect_err("peak below live");
    assert!(errors.contains(&WasmMetricError::HostHeapPeakBelowLive {
        live_bytes: 100,
        peak_bytes: 50,
    }));
}

#[test]
fn guest_allocator_sampling_is_distinct_from_host_heap() {
    let host = HeapMeasure::new(1_048_576, 2_097_152, 10);
    let allocator = AllocationSampleMeasure::new(4_096, 8, Some(1_024));
    assert_eq!(allocator.estimated_live_bytes(), Some(8_192));

    let memory = WasmMemoryBreakdown {
        host_heap: host,
        guest_allocator: Some(allocator),
        ..WasmMemoryBreakdown::default()
    };
    assert!(memory.has_guest_allocator_samples());
    assert_eq!(memory.host_heap.live_bytes, 1_048_576);

    let summary = summary_with_memory(memory);
    assert!(
        summary
            .disclosures
            .contains(&WasmDisclosure::GuestAllocatorIsSampledEstimate)
    );
    assert!(
        !summary
            .warnings
            .contains(&WasmWarning::MissingGuestAllocatorSamples)
    );

    let missing = summary_with_memory(WasmMemoryBreakdown {
        host_heap: host,
        ..WasmMemoryBreakdown::default()
    });
    assert!(
        missing
            .warnings
            .contains(&WasmWarning::MissingGuestAllocatorSamples)
    );

    let invalid = summary_with_memory(WasmMemoryBreakdown {
        guest_allocator: Some(AllocationSampleMeasure::new(10, 0, Some(0))),
        ..WasmMemoryBreakdown::default()
    });
    let errors = invalid.validate().expect_err("invalid sampling metadata");
    assert!(errors.contains(&WasmMetricError::SamplingWithoutSamples { sampled_bytes: 10 }));
    assert!(errors.contains(&WasmMetricError::ZeroSamplingInterval));

    // The raw sampled total is not rescaled without a known interval.
    assert_eq!(
        AllocationSampleMeasure::new(4_096, 8, None).estimated_live_bytes(),
        Some(4_096)
    );
    assert_eq!(
        AllocationSampleMeasure::new(4_096, 0, Some(1_024)).estimated_live_bytes(),
        None
    );
}

#[test]
fn wasi_waits_stay_separate_from_guest_cpu() {
    assert_eq!(
        classify_wasi_frame("wasi:io/poll#poll"),
        Some(WasmWaitKind::Poll)
    );
    assert_eq!(classify_wasi_frame("poll_oneoff"), Some(WasmWaitKind::Poll));
    assert_eq!(
        classify_wasi_frame("fd_read"),
        Some(WasmWaitKind::Filesystem)
    );
    assert_eq!(
        classify_wasi_frame("clock_time_get"),
        Some(WasmWaitKind::ClockSleep)
    );
    assert_eq!(
        classify_wasi_frame("sock_recv"),
        Some(WasmWaitKind::Sockets)
    );
    assert_eq!(
        classify_wasi_frame("wasi:http/types"),
        Some(WasmWaitKind::Http)
    );
    assert_eq!(
        classify_wasi_frame("pthread_mutex_lock"),
        Some(WasmWaitKind::LockOther)
    );
    assert_eq!(classify_wasi_frame("std::thread::spawn"), None);

    let mut waits = WasmWaitBreakdown::default();
    waits.record_event(WasmWaitKind::Poll, 1_000, Some(800));
    waits.record_event(WasmWaitKind::Filesystem, 400, None);
    waits.record_event(WasmWaitKind::ClockSleep, 200, Some(150));
    waits.guest_cpu.record(5_000);

    assert_eq!(waits.poll, WaitMeasure::new(1_000, Some(800), 1));
    assert_eq!(waits.total_cumulative_wait_nanos(), 1_600);
    assert_eq!(waits.total_wall_union_nanos(), None);
    assert_eq!(
        waits.unverified_wall_union_buckets(),
        vec![WasmWaitKind::Filesystem]
    );
    assert_eq!(waits.guest_cpu, TimeMeasure::new(5_000, 1));
    assert_eq!(waits.total_cumulative_wait_nanos(), 1_600);

    let unverified = summary_with_waits(waits.clone());
    assert!(
        unverified
            .warnings
            .contains(&WasmWarning::UnverifiedWallUnion {
                buckets: vec![WasmWaitKind::Filesystem],
            })
    );
    assert!(
        unverified
            .disclosures
            .contains(&WasmDisclosure::CumulativeWaitIsNotWallTime)
    );
    assert!(
        unverified
            .disclosures
            .contains(&WasmDisclosure::GuestCpuIsSeparateFromWaits)
    );

    waits.record_wall_union(WasmWaitKind::Filesystem, 250);
    assert_eq!(waits.total_wall_union_nanos(), Some(1_200));
    assert_ne!(
        waits.total_wall_union_nanos(),
        Some(waits.total_cumulative_wait_nanos())
    );
    let verified = summary_with_waits(waits);
    assert!(verified.validate().is_ok());
    assert!(
        verified
            .disclosures
            .contains(&WasmDisclosure::WallUnionAssumesDisjointBuckets)
    );

    let mut bad_union = WasmWaitBreakdown::default();
    bad_union.record_event(WasmWaitKind::Poll, 100, Some(200));
    let errors = summary_with_waits(bad_union)
        .validate()
        .expect_err("union above cumulative");
    assert!(
        errors.contains(&WasmMetricError::WallUnionExceedsCumulative {
            bucket: WasmWaitKind::Poll,
            wall_union_nanos: 200,
            cumulative_nanos: 100,
        })
    );

    let mut union_without_events = WasmWaitBreakdown::default();
    union_without_events.record_wall_union(WasmWaitKind::Poll, 50);
    let errors = summary_with_waits(union_without_events)
        .validate()
        .expect_err("union without events");
    assert!(errors.contains(&WasmMetricError::WallUnionWithoutEvents {
        bucket: WasmWaitKind::Poll,
        wall_union_nanos: 50,
    }));
}

#[test]
fn hostcall_and_phase_classifiers_route_frames() {
    assert_eq!(
        classify_hostcall_frame("wasi:io/poll#poll"),
        Some(HostcallKind::Wait(WasmWaitKind::Poll))
    );
    assert_eq!(
        classify_hostcall_frame("wasmtime_runtime::traphandlers::catch_traps"),
        Some(HostcallKind::Boundary)
    );
    assert_eq!(
        classify_hostcall_frame("hostcall_enter"),
        Some(HostcallKind::Boundary)
    );
    assert_eq!(classify_hostcall_frame("std::thread::spawn"), None);

    assert_eq!(
        classify_phase_frame("wasmtime::module::validate"),
        Some(WasmPhase::Validation)
    );
    assert_eq!(
        classify_phase_frame("wasmtime::instance::Instance::new"),
        Some(WasmPhase::Instantiation)
    );
    assert_eq!(
        classify_phase_frame("wasm_to_js::call"),
        Some(WasmPhase::Boundary)
    );
    assert_eq!(
        classify_phase_frame("v8::internal::wasm::baseline_compiler::CompileLiftoff"),
        Some(WasmPhase::Compilation(WasmCompileKind::Liftoff))
    );
}

#[test]
fn rejects_missing_event_denominators() {
    let mut phases = WasmPhaseBreakdown {
        validation: TimeMeasure::new(100, 0),
        ..WasmPhaseBreakdown::default()
    };
    phases.compilation.winch = TimeMeasure::new(50, 0);
    let waits = WasmWaitBreakdown {
        poll: WaitMeasure::new(200, None, 0),
        guest_cpu: TimeMeasure::new(300, 0),
        ..WasmWaitBreakdown::default()
    };
    let summary = WasmResourceSummary::from_parts(phases, WasmMemoryBreakdown::default(), waits);
    let errors = summary.validate().expect_err("missing denominators");

    assert!(errors.contains(&WasmMetricError::MissingEventDenominator {
        population: "validation".to_owned(),
        nanos: 100,
    }));
    assert!(errors.contains(&WasmMetricError::MissingEventDenominator {
        population: "winch".to_owned(),
        nanos: 50,
    }));
    assert!(errors.contains(&WasmMetricError::MissingEventDenominator {
        population: "wait:poll".to_owned(),
        nanos: 200,
    }));
    assert!(errors.contains(&WasmMetricError::MissingEventDenominator {
        population: "wait_guest_cpu".to_owned(),
        nanos: 300,
    }));

    // Counterexample: a zero duration with events is a valid population.
    let valid = WasmResourceSummary::from_parts(
        WasmPhaseBreakdown {
            validation: TimeMeasure::new(0, 5),
            ..WasmPhaseBreakdown::default()
        },
        WasmMemoryBreakdown::default(),
        WasmWaitBreakdown::default(),
    );
    assert!(valid.validate().is_ok());
}

#[test]
fn serde_round_trip_and_text_render_all_populations() {
    let mut phases = WasmPhaseBreakdown::default();
    phases.record(WasmPhase::Compilation(WasmCompileKind::Cranelift), 100);
    phases.record(WasmPhase::Instantiation, 20);
    phases.record(WasmPhase::GuestExecution, 1_000);
    phases.record(WasmPhase::Boundary, 5);

    let memory = WasmMemoryBreakdown {
        host_heap: HeapMeasure::new(1_000, 2_000, 2),
        linear_memory: LinearMemoryMeasure {
            virtual_guard_bytes: WASM_32_VIRTUAL_GUARD_BYTES,
            committed_pages: 2,
            peak_pages: 2,
            grow_events: 1,
            table_elements: 16,
            instance_count: 1,
            ..LinearMemoryMeasure::default()
        },
        guest_allocator: Some(AllocationSampleMeasure::new(4_096, 4, Some(1_024))),
    };

    let mut waits = WasmWaitBreakdown::default();
    waits.record_event(WasmWaitKind::Poll, 1_000, Some(800));
    waits.guest_cpu.record(4_000);

    let summary = WasmResourceSummary::from_parts(phases, memory, waits);
    assert!(summary.validate().is_ok());

    let json = serde_json::to_string(&summary).expect("serialize");
    let round_trip: WasmResourceSummary = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(summary, round_trip);

    let text = summary.text();
    for needle in [
        "wasm phases",
        "compilation/cranelift",
        "startup total",
        "steady-state guest execution",
        "JS/WASM boundary",
        "host runtime heap",
        "guest linear memory",
        "virtual guard",
        "guest allocator",
        "wasm waits",
        "cumulative",
        "wall union",
        "guest CPU",
        "warnings",
        "disclosures",
    ] {
        assert!(text.contains(needle), "text missing {needle}: {text}");
    }
    let linear = summary.memory.linear_memory;
    assert!(text.contains(&format!("committed {} B", linear.committed_bytes())));
    assert!(text.contains(&format!(
        "virtual guard {} B reserved",
        linear.virtual_guard_bytes
    )));
}
