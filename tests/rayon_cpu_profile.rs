use std::path::Path;

use hotlap::analysis::{analyze_input, render_analysis_report};
use hotlap::backends::macos_xctrace::MacosXctraceBackend;
use hotlap::backends::{ProfileRequest, ProfilerBackend};
use hotlap::cli::{
    DEFAULT_PROFILE_DURATION_SECS, PerfCallGraph, PerfEvent, ProfileKind, SymbolizerKind,
};
use hotlap::process::{CommandOutput, CommandRunner, CommandSpec};
use hotlap::summary::rayon::{
    RAYON_SUMMARY_SCHEMA_VERSION, RayonWorkerBasis, summarize_folded_rayon_with_threads,
};
use hotlap::summary::threads::ThreadProfileSummary;
use serde_json::Value;

struct FixtureXctraceRunner {
    xml: String,
    pid: u32,
}

impl CommandRunner for FixtureXctraceRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        let args = command.args.as_slice();
        if args == ["--version"] || args == ["version"] {
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: b"xctrace fake version\n".to_vec(),
                stderr: Vec::new(),
            });
        }
        if args.iter().any(|arg| arg == "--toc") {
            let toc = format!(
                r#"<trace-toc><run number="1"><data><target><process type="launched" pid="{}" return-exit-status="0"/></target></data></run></trace-toc>"#,
                self.pid
            );
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: toc.into_bytes(),
                stderr: Vec::new(),
            });
        }
        if args.iter().any(|arg| arg == "record") {
            if let Some(idx) = args.iter().position(|arg| arg == "--output") {
                std::fs::create_dir_all(&args[idx + 1])?;
            }
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        if args.iter().any(|arg| arg == "export") {
            if let Some(idx) = args.iter().position(|arg| arg == "--output") {
                std::fs::write(&args[idx + 1], &self.xml)?;
            }
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

fn cpu_request(out_dir: std::path::PathBuf) -> ProfileRequest {
    ProfileRequest {
        kind: ProfileKind::Cpu,
        command: vec!["target/release/app".to_owned()],
        out_dir,
        name: None,
        json: false,
        symbols: true,
        symbolizer: SymbolizerKind::RustAddr2line,
        frequency: 997,
        event: PerfEvent::Default,
        call_graph: PerfCallGraph::Dwarf,
        pid: None,
        tids: Vec::new(),
        threads_of_pid: None,
        duration_secs: DEFAULT_PROFILE_DURATION_SECS,
        offcpu_method: None,
        async_backend: None,
        tokio_console_addr: None,
    }
}

#[test]
fn non_rayon_folded_and_run_profiles_omit_rayon_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let folded_path = dir.path().join("stacks.folded");
    let folded = "\
rayon-0;app::compute;crayon::blend 60
app;app::rayon::helper;app::rayon_core::wrap 25
main;hotlap_rayon::instrument;<app::Box<rayon::iter::Empty<u32>> as core::fmt::Debug>::fmt 15
";
    std::fs::write(&folded_path, folded).unwrap();

    let analysis = analyze_input(&folded_path, None).unwrap();
    assert_eq!(analysis.rayon, None);

    let json: Value =
        serde_json::from_str(&render_analysis_report(&analysis, true).unwrap()).unwrap();
    assert!(json.get("rayon").is_none());

    let text = render_analysis_report(&analysis, false).unwrap();
    assert!(!text.contains("Rayon (sampled CPU stacks)"));

    let xctrace_xml = r#"<trace>
        <row>
            <process pid="99"/>
            <thread fmt="rayon-0"><tid>101</tid></thread>
            <weight>1000</weight>
            <backtrace>
                <frame name="crayon::render"/>
                <frame name="app::rayon::config"/>
                <frame name="thread_start"/>
            </backtrace>
        </row>
    </trace>"#;
    let runner = FixtureXctraceRunner {
        xml: xctrace_xml.to_owned(),
        pid: 99,
    };
    let result = MacosXctraceBackend::new(&runner)
        .profile(&cpu_request(dir.path().join("macos-non-rayon")))
        .unwrap();
    let summary_json: Value =
        serde_json::from_str(&std::fs::read_to_string(result.layout.summary_json()).unwrap())
            .unwrap();
    assert!(summary_json.get("rayon").is_none());
    let summary_txt = std::fs::read_to_string(result.layout.summary_txt()).unwrap();
    assert!(!summary_txt.contains("Rayon (sampled CPU stacks)"));
}

const RAYON_TRACE: &str = r#"<trace>
        <row>
            <process pid="42"/>
            <thread fmt="Main Thread"><tid>201</tid></thread>
            <weight>1000</weight>
            <backtrace>
                <frame name="app::startup"/>
                <frame name="main"/>
            </backtrace>
        </row>
        <row>
            <process pid="42"/>
            <thread fmt="worker-0"><tid>202</tid></thread>
            <weight>6000</weight>
            <backtrace>
                <frame name="app::transform"/>
                <frame name="&lt;rayon_core::job::StackJob&lt;L,F,R&gt; as rayon_core::job::Job&gt;::execute"/>
                <frame name="rayon_core::registry::main_loop"/>
                <frame name="_pthread_start"/>
                <frame name="thread_start"/>
            </backtrace>
        </row>
        <row>
            <process pid="42"/>
            <thread fmt="worker-0"><tid>202</tid></thread>
            <weight>2000</weight>
            <backtrace>
                <frame name="rayon::iter::plumbing::bridge_producer_consumer::helper"/>
                <frame name="rayon_core::join::join_context"/>
                <frame name="rayon_core::registry::main_loop"/>
                <frame name="_pthread_start"/>
                <frame name="thread_start"/>
            </backtrace>
        </row>
        <row>
            <process pid="42"/>
            <thread fmt="worker-1"><tid>203</tid></thread>
            <weight>1000</weight>
            <backtrace>
                <frame name="__psynch_cvwait"/>
                <frame name="std::thread::park"/>
                <frame name="rayon_core::sleep::Sleep::sleep"/>
                <frame name="rayon_core::registry::WorkerThread::wait_until_cold"/>
                <frame name="_pthread_start"/>
                <frame name="thread_start"/>
            </backtrace>
        </row>
        <row>
            <process pid="42"/>
            <thread fmt="worker-1"><tid>203</tid></thread>
            <weight>1000</weight>
            <backtrace>
                <frame name="app::transform"/>
                <frame name="&lt;core::iter::adapters::map::Map&lt;I,F&gt; as rayon::iter::ParallelIterator&gt;::for_each"/>
                <frame name="rayon_core::registry::main_loop"/>
                <frame name="_pthread_start"/>
                <frame name="thread_start"/>
            </backtrace>
        </row>
    </trace>"#;

#[test]
fn macos_xctrace_detects_rayon_and_preserves_exact_tid_imbalance_through_analyze() {
    let dir = tempfile::tempdir().unwrap();
    let runner = FixtureXctraceRunner {
        xml: RAYON_TRACE.to_owned(),
        pid: 42,
    };
    let result = MacosXctraceBackend::new(&runner)
        .profile(&cpu_request(dir.path().join("macos-rayon")))
        .unwrap();

    let summary_json: Value =
        serde_json::from_str(&std::fs::read_to_string(result.layout.summary_json()).unwrap())
            .unwrap();
    let rayon = &summary_json["rayon"];
    assert_eq!(rayon["schema_version"], RAYON_SUMMARY_SCHEMA_VERSION);
    assert_eq!(rayon["total_weight"], 11_000);
    assert_eq!(rayon["rayon_weight"], 10_000);
    assert_eq!(rayon["non_rayon_weight"], 1_000);
    assert_eq!(rayon["work"]["scheduler"]["weight"], 3_000);
    assert_eq!(rayon["work"]["iterators"]["weight"], 0);
    assert_eq!(rayon["work"]["application"]["weight"], 7_000);

    let balance = &rayon["worker_balance"];
    assert_eq!(balance["basis"], "sampled_thread_ids");
    assert_eq!(balance["worker_count"], 2);
    assert_eq!(balance["min_weight"], 2_000);
    assert_eq!(balance["max_weight"], 8_000);
    assert_eq!(balance["max_to_min_ratio"], 4.0);
    assert_eq!(balance["workers"][0]["tid"], 202);
    assert_eq!(balance["workers"][0]["weight"], 8_000);
    assert_eq!(balance["workers"][0]["scheduler_weight"], 2_000);
    assert_eq!(balance["workers"][0]["application_weight"], 6_000);
    assert_eq!(balance["workers"][1]["tid"], 203);
    assert_eq!(balance["workers"][1]["weight"], 2_000);
    assert_eq!(balance["workers"][1]["scheduler_weight"], 1_000);
    assert_eq!(balance["workers"][1]["application_weight"], 1_000);

    let summary_txt = std::fs::read_to_string(result.layout.summary_txt()).unwrap();
    assert!(summary_txt.contains("Rayon (sampled CPU stacks)"));
    assert!(summary_txt.contains("sampled_thread_ids"));
    assert!(summary_txt.contains("max/min 4.00x"));

    // Verify `analyze` reuses exact per-tid imbalance from `summary.json` even
    // though xctrace `stacks.folded` starts at `thread_start`.
    let analysis = analyze_input(result.layout.root(), None).unwrap();
    let analyzed_rayon = analysis.rayon.as_ref().expect("rayon analysis");
    let analyzed_balance = analyzed_rayon
        .worker_balance
        .as_ref()
        .expect("reused worker balance");
    assert_eq!(analyzed_balance.basis, RayonWorkerBasis::SampledThreadIds);
    assert_eq!(analyzed_balance.worker_count, 2);
    assert_eq!(analyzed_balance.max_weight, 8_000);
    assert_eq!(analyzed_balance.min_weight, 2_000);
    assert_eq!(analyzed_balance.max_to_min_ratio, Some(4.0));

    let analyzed_text = render_analysis_report(&analysis, false).unwrap();
    assert!(analyzed_text.contains("Rayon (sampled CPU stacks)"));
    assert!(analyzed_text.contains("tid 202 (worker-0): 8000"));
    assert!(analyzed_text.contains("max/min 4.00x"));
}

#[test]
fn linux_perf_style_run_dir_preserves_profile_threads_imbalance_in_analyze() {
    let folded = "\
rayon_worker_0;rayon_core::registry::main_loop;rayon_core::job::JobRef::execute;app::compute 700
rayon_worker_0;rayon_core::registry::WorkerThread::wait_until_cold;rayon_core::sleep::Sleep::sleep;std::thread::park;futex_wait_[k] 100
rayon_worker_1;rayon_core::registry::main_loop;rayon_core::job::JobRef::execute;app::compute 200
main;app::setup 100
";
    let threads = vec![
        ThreadProfileSummary {
            pid: Some(10),
            tid: 11,
            comm: "rayon worker 0".to_owned(),
            samples: 8,
            weighted_samples: 800,
            first_sample_ns: Some(0),
            last_sample_ns: Some(1_000),
            cpus: vec![0],
        },
        ThreadProfileSummary {
            pid: Some(10),
            tid: 12,
            comm: "rayon worker 1".to_owned(),
            samples: 2,
            weighted_samples: 200,
            first_sample_ns: Some(0),
            last_sample_ns: Some(1_000),
            cpus: vec![1],
        },
        ThreadProfileSummary {
            pid: Some(10),
            tid: 10,
            comm: "main".to_owned(),
            samples: 1,
            weighted_samples: 100,
            first_sample_ns: Some(0),
            last_sample_ns: Some(100),
            cpus: vec![2],
        },
    ];
    let rayon = summarize_folded_rayon_with_threads(folded, &threads, false).unwrap();
    assert_eq!(rayon.worker_balance.as_ref().unwrap().worker_count, 2);

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stacks.folded"), folded).unwrap();
    std::fs::write(
        dir.path().join("run.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "profile_kind": "cpu",
            "actual_backend": "linux_perf",
            "measurement": { "event": "cycles" },
            "requested_controls": { "symbols": true },
            "artifacts": ["stacks.folded"]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("summary.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "folded_lines": 4,
            "folded_bytes": folded.len(),
            "total_count": 1100,
            "rayon": rayon
        }))
        .unwrap(),
    )
    .unwrap();

    let analysis = analyze_input(dir.path(), None).unwrap();
    let analyzed_rayon = analysis.rayon.as_ref().expect("rayon detected");
    assert_eq!(analyzed_rayon.total_weight, 1100);
    assert_eq!(analyzed_rayon.rayon_weight, 1000);
    assert_eq!(analyzed_rayon.work.scheduler.weight, 100);
    assert_eq!(analyzed_rayon.work.application.weight, 900);
    let balance = analyzed_rayon
        .worker_balance
        .as_ref()
        .expect("worker balance from summary.json");
    assert_eq!(balance.basis, RayonWorkerBasis::ProfileThreadsByComm);
    assert_eq!(balance.worker_count, 2);
    assert_eq!(balance.max_to_min_ratio, Some(4.0));
    assert_eq!(balance.workers[0].tid, Some(11));
    assert_eq!(balance.workers[1].tid, Some(12));
    assert!(
        analyzed_rayon
            .caveats
            .iter()
            .any(|c| c.contains("profile.threads"))
    );
}

#[test]
fn standalone_folded_without_distinct_roots_omits_worker_balance() {
    let folded = "\
thread_start;_pthread_start;rayon_core::registry::main_loop;app::work 500
thread_start;_pthread_start;rayon_core::registry::WorkerThread::wait_until_cold;rayon_core::sleep::Sleep::sleep;__psynch_cvwait 250
";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unnamed.folded");
    std::fs::write(&path, folded).unwrap();
    let analysis = analyze_input(&path, None).unwrap();
    let rayon = analysis.rayon.expect("rayon summary");
    assert!(rayon.worker_balance.is_none());
    assert!(
        rayon
            .caveats
            .iter()
            .any(|c| c.contains("distinct per-worker"))
    );
    assert_eq!(rayon.work.scheduler.weight, 250);
    assert_eq!(rayon.work.application.weight, 500);
    assert!(!Path::new(&analysis.source.path).as_os_str().is_empty());
}

#[test]
fn offcpu_profiles_do_not_attach_cpu_rayon_summary() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("stacks.folded"),
        "rayon-0;rayon_core::sleep::Sleep::sleep;__psynch_cvwait 1000\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("run.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "profile_kind": "offcpu",
            "actual_backend": "offcpu",
            "requested_controls": { "symbols": true },
            "artifacts": ["stacks.folded"]
        }))
        .unwrap(),
    )
    .unwrap();
    let analysis = analyze_input(dir.path(), None).unwrap();
    assert_eq!(analysis.rayon, None);
}
