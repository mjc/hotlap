use hotlap::backends::fake::FakeBackend;
use hotlap::backends::{ProfileRequest, ProfilerBackend};
use hotlap::cli::{PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind};

#[test]
fn fake_backend_writes_required_artifacts() {
    let root = tempfile::tempdir().expect("tempdir");
    let request = ProfileRequest {
        kind: ProfileKind::Cpu,
        command: vec!["true".to_string()],
        out_dir: root.path().join("fake-run"),
        name: Some("fake".to_string()),
        json: false,
        symbols: false,
        symbolizer: SymbolizerKind::Addr2line,
        frequency: 997,
        event: PerfEvent::CpuClock,
        call_graph: PerfCallGraph::Fp,
        pid: None,
        tids: Vec::new(),
        threads_of_pid: None,
        duration_secs: 3600,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    };

    let result = FakeBackend.profile(&request).expect("fake profile");

    assert_eq!(
        result.manifest.actual_backend,
        hotlap::manifest::BackendName::Fake
    );
    assert!(result.layout.run_json().is_file());
    assert!(result.layout.stdout_log().is_file());
    assert!(result.layout.stderr_log().is_file());
    assert!(result.layout.command_txt().is_file());
    assert!(result.layout.summary_txt().is_file());
    assert!(result.layout.summary_json().is_file());
    assert!(result.layout.tool_errors_log().is_file());
}
