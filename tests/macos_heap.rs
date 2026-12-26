use hotlap::cli::Cli;
use hotlap::process::{CommandOutput, CommandPurpose, CommandRunner, CommandSpec};
use std::sync::Mutex;

struct Recorder {
    calls: Mutex<Vec<String>>,
    events: &'static str,
    workload_status: Option<i32>,
    workload_stdout: &'static [u8],
    workload_stderr: &'static str,
    trigger_stop: bool,
    stop_count: usize,
    capture_status: Option<i32>,
    capture_stderr: &'static str,
    write_graph: bool,
    scan_status: Option<i32>,
    scan_stdout: &'static str,
    cancellation_signal: Option<i32>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            events: "ALLOC 0x10-0x1f [size=16]: a\n",
            workload_status: Some(0),
            workload_stdout: b"workload stdout\n",
            workload_stderr: "",
            trigger_stop: true,
            stop_count: 1,
            capture_status: Some(0),
            capture_stderr: "",
            write_graph: true,
            scan_status: Some(1),
            scan_stdout: "Process 8: 1 leak for 16 total leaked bytes.\n",
            cancellation_signal: None,
        }
    }
}

impl CommandRunner for Recorder {
    fn run(&self, cmd: &CommandSpec) -> std::io::Result<CommandOutput> {
        self.calls.lock().unwrap().push(cmd.program.clone());
        match cmd.program.as_str() {
            "leaks" if cmd.args.iter().any(|a| a.starts_with("--outputGraph=")) => {
                assert_eq!(cmd.purpose, CommandPurpose::Finalization);
                assert!(!cmd.interactive);
                assert!(cmd.args.iter().any(|a| a == "--noContent"));
                assert!(cmd.args.iter().any(|a| a == "--fullStackHistory"));
                assert_eq!(cmd.args.last().map(String::as_str), Some("4242"));
                if self.write_graph {
                    let graph = cmd
                        .args
                        .iter()
                        .find_map(|a| a.strip_prefix("--outputGraph="))
                        .unwrap();
                    std::fs::write(graph, b"example graph")?;
                }
                Ok(CommandOutput {
                    status_code: self.capture_status,
                    stdout: Vec::new(),
                    stderr: self.capture_stderr.as_bytes().to_vec(),
                })
            }
            "leaks" => {
                assert_eq!(cmd.purpose, CommandPurpose::Finalization);
                assert!(!cmd.interactive);
                assert_eq!(&cmd.args[..2], ["--noContent", "-q"]);
                assert!(std::path::Path::new(&cmd.args[2]).is_file());
                Ok(CommandOutput {
                    status_code: self.scan_status,
                    stdout: self.scan_stdout.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })
            }
            "malloc_history" => {
                assert_eq!(cmd.purpose, CommandPurpose::Finalization);
                assert!(std::path::Path::new(&cmd.args[0]).is_file());
                assert!(cmd.args.iter().any(|a| a == "-allEvents"));
                Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: self.events.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })
            }
            other => panic!("unexpected program {other}"),
        }
    }

    fn run_with_stop_hook(
        &self,
        cmd: &CommandSpec,
        on_stop: &mut dyn FnMut(u32) -> std::io::Result<()>,
    ) -> std::io::Result<CommandOutput> {
        self.calls.lock().unwrap().push(cmd.program.clone());
        assert_eq!(cmd.program, "work load");
        assert_eq!(cmd.args, ["--flag"]);
        assert_eq!(cmd.purpose, CommandPurpose::Recording);
        assert!(cmd.interactive && cmd.capture_output);
        assert!(
            cmd.env
                .contains(&("MallocStackLoggingNoCompact".into(), "1".into()))
        );
        assert!(cmd.env.contains(&(
            "MallocStackLoggingDontDeleteStackLogFile".into(),
            "1".into()
        )));
        assert!(
            cmd.env.iter().any(
                |(k, v)| k == "MallocStackLoggingDirectory" && std::path::Path::new(v).is_dir()
            )
        );
        assert!(
            cmd.env
                .iter()
                .any(|(k, v)| k == "DYLD_INSERT_LIBRARIES" && v.contains("libLeaksAtExit.dylib"))
        );
        if self.trigger_stop {
            for _ in 0..self.stop_count {
                on_stop(4242)?;
            }
        }
        Ok(CommandOutput {
            status_code: self.workload_status,
            stdout: self.workload_stdout.to_vec(),
            stderr: self.workload_stderr.as_bytes().to_vec(),
        })
    }

    fn cancellation_signal(&self) -> Option<i32> {
        self.cancellation_signal
    }
}

struct ProfileOutcome {
    exit_code: u8,
    summary_json: serde_json::Value,
    summary_txt: String,
    manifest: serde_json::Value,
    run_json: serde_json::Value,
}

fn run_with_recorder(
    runner: Recorder,
) -> Result<(ProfileOutcome, tempfile::TempDir), (String, tempfile::TempDir)> {
    let root = tempfile::tempdir().unwrap();
    let cli = Cli::parse_from([
        "hotlap",
        "heap",
        "--json",
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "work load",
        "--flag",
    ]);
    let result = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos");
    let calls = runner.calls.into_inner().unwrap();
    assert_eq!(calls.first().map(String::as_str), Some("work load"));
    let output = match result {
        Ok(output) => output,
        Err(error) => return Err((error.to_string(), root)),
    };
    let manifest: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    let run_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("run.json")).unwrap()).unwrap();
    assert_eq!(
        manifest, run_json,
        "CLI JSON stdout and run.json must agree"
    );
    assert_eq!(manifest["actual_backend"], "macos_malloc_history");
    for path in manifest["artifacts"].as_array().unwrap() {
        assert!(std::path::Path::new(path.as_str().unwrap()).exists());
    }
    let summary_bytes = std::fs::read(root.path().join("summary.json")).unwrap();
    assert!(
        summary_bytes.ends_with(b"\n"),
        "heap summary.json missing trailing newline"
    );
    let summary_json = serde_json::from_slice(&summary_bytes).unwrap();
    let summary_txt = std::fs::read_to_string(root.path().join("summary.txt")).unwrap();
    Ok((
        ProfileOutcome {
            exit_code: output.exit_code,
            summary_json,
            summary_txt,
            manifest,
            run_json,
        },
        root,
    ))
}

fn profile_with_stderr(
    events: &'static str,
    record_stderr: &'static str,
) -> Result<(serde_json::Value, String, serde_json::Value), String> {
    let runner = Recorder {
        events,
        workload_stderr: record_stderr,
        ..Recorder::default()
    };
    run_with_recorder(runner)
        .map(|(outcome, _)| (outcome.summary_json, outcome.summary_txt, outcome.manifest))
        .map_err(|(err, _)| err)
}

fn profile(events: &'static str) -> Result<serde_json::Value, String> {
    profile_with_stderr(events, "").map(|(summary, _, _)| summary)
}

#[test]
fn tracks_peak_temporary_and_reused_addresses_excluding_vm_regions() {
    let (result, summary_txt, manifest) = profile_with_stderr(
        "VM_ALLOC 0x500-0x5ff [size=256]: vm\n\
ALLOC 0x10-0x1f [size=16]: a\n\
ALLOC 0x20-0x3f [size=32]: b\n\
FREE  0x20: release\n\
ALLOC 0x20-0x23 [size=4]: c\n",
        "leaks(1) MallocStackLogging: stack logging compaction turned off; size of log files on disk can increase rapidly\n",
    )
    .unwrap();
    assert_eq!(result["total_allocations"], 3);
    assert_eq!(result["peak_heap_bytes"], 48);
    assert_eq!(result["temporary_allocations"], 1);
    assert_eq!(result["leaked_bytes"], 16);
    assert!(
        summary_txt
            .contains("temporary memory allocations: 1 (process-wide adjacent ALLOC/FREE pairs)")
    );
    assert!(
        manifest["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d.as_str().is_some_and(|s| s.contains("process-wide")))
    );
}

#[test]
fn counts_temporary_allocations_matching_heaptrack_semantics() {
    // Nested: ALLOC A, ALLOC B, FREE B, FREE A -> only B is temporary.
    let nested = profile(
        "ALLOC 0x10-0x1f [size=16]: a\n\
ALLOC 0x20-0x3f [size=32]: b\n\
FREE  0x20: free b\n\
FREE  0x10: free a\n",
    )
    .unwrap();
    assert_eq!(nested["temporary_allocations"], 1);
    assert_eq!(nested["peak_heap_bytes"], 48);

    // Interleaved: ALLOC A, ALLOC B, FREE A, FREE B -> neither is temporary.
    let interleaved = profile(
        "ALLOC 0x10-0x1f [size=16]: a\n\
ALLOC 0x20-0x3f [size=32]: b\n\
FREE  0x10: free a\n\
FREE  0x20: free b\n",
    )
    .unwrap();
    assert_eq!(interleaved["temporary_allocations"], 0);
    assert_eq!(interleaved["peak_heap_bytes"], 48);

    // Reused addresses: two adjacent pairs reusing 0x20 plus one non-adjacent reuse.
    let reused = profile(
        "ALLOC 0x20-0x2f [size=16]: first\n\
FREE  0x20: free first\n\
ALLOC 0x20-0x3f [size=32]: second\n\
ALLOC 0x40-0x4f [size=16]: other\n\
FREE  0x20: free second\n\
ALLOC 0x20-0x27 [size=8]: third\n\
FREE  0x20: free third\n\
FREE  0x40: free other\n",
    )
    .unwrap();
    assert_eq!(reused["total_allocations"], 4);
    assert_eq!(reused["temporary_allocations"], 2);
    assert_eq!(reused["peak_heap_bytes"], 48);

    // VM events interleaved between ALLOC and FREE do not break temporary pairing.
    let vm_between = profile(
        "ALLOC 0x10-0x1f [size=16]: a\n\
VM_ALLOC 0x500-0x5ff [size=256]: vm\n\
VM_DEALLOC  0x500: vm\n\
FREE  0x10: free a\n",
    )
    .unwrap();
    assert_eq!(vm_between["total_allocations"], 1);
    assert_eq!(vm_between["temporary_allocations"], 1);
    assert_eq!(vm_between["peak_heap_bytes"], 16);
}

#[test]
fn rejects_compacted_stderr_and_inconsistent_or_truncated_history() {
    assert!(
        profile_with_stderr(
            "ALLOC 0x10-0x1f [size=16]: a\nFREE  0x10: a\n",
            "leaks(1) MallocStackLogging: recording malloc and VM allocation stacks to disk using standard recorder\n",
        )
        .is_err()
    );
    assert!(
        profile_with_stderr(
            "ALLOC 0x10-0x1f [size=16]: a\nFREE  0x10: a\n",
            "leaks(1) MallocStackLogging: recording malloc (and VM allocation) stacks using lite mode\n",
        )
        .is_err()
    );
    // Also reject compacted/lite stderr emitted by the leaks capture process.
    let (err, _) = run_with_recorder(Recorder {
        capture_stderr: "leaks(1) MallocStackLogging: recording malloc (and VM allocation) stacks using lite mode\n",
        ..Recorder::default()
    })
    .err()
    .unwrap();
    assert!(err.contains("compaction enabled or lite mode"), "{err}");

    for events in [
        "VM_ALLOC 0x10-0x1f [size=16]: stack",
        "ALLOC bad",
        "ALLOC 0x10-0x1f [size=16]",
        "ALLOC 0x10-0x2f [size=16]: mismatch",
        "ALLOC 0x20-0x10 [size=16]: inverted",
        "FREE  0x12: unknown",
        "ALLOC 0x20-0x21 [size=2]: a\nALLOC 0x20-0x24 [size=5]: b",
        "malloc_history Report Version:  2.0\nProcess: work [1]\n----\nALLOC 0x10-0x1f [size=16]: a\n",
        "malloc_history Report Version:  2.0\nProcess: work [1]\n----\nALLOC 0x10-0x1f [size=16]: a\npartial\nBinary Images:\n",
        "malloc_history Report Version:  2.0\nProcess: work [1]\n",
    ] {
        assert!(profile(events).is_err(), "expected error for: {events:?}");
    }
}

#[test]
fn propagates_exit_0_clean_exit_0_with_leaks_and_exit_7_while_preserving_artifacts() {
    // Exit 0 with 0 leaks.
    let (clean, _dir) = run_with_recorder(Recorder {
        workload_status: Some(0),
        scan_status: Some(0),
        scan_stdout: "Process 8: 0 leaks for 0 total leaked bytes.\n",
        ..Recorder::default()
    })
    .ok()
    .unwrap();
    assert_eq!(clean.exit_code, 0);
    assert_eq!(clean.manifest["exit_status"], 0);
    assert_eq!(clean.run_json["exit_status"], 0);
    assert_eq!(clean.summary_json["leaked_bytes"], 0);

    // Clean child (exit 0) with detected leaks (scan status 1): CLI & JSON remain 0.
    let (leaking_clean, _dir) = run_with_recorder(Recorder {
        workload_status: Some(0),
        scan_status: Some(1),
        scan_stdout: "Process 8: 1 leak for 12345 total leaked bytes.\n",
        ..Recorder::default()
    })
    .ok()
    .unwrap();
    assert_eq!(leaking_clean.exit_code, 0);
    assert_eq!(leaking_clean.manifest["exit_status"], 0);
    assert_eq!(leaking_clean.run_json["exit_status"], 0);
    assert_eq!(leaking_clean.summary_json["leaked_bytes"], 12345);

    // Nonzero workload exit 7: preserves memgraph, history, summary, and reports 7 everywhere.
    let (exit7, dir7) = run_with_recorder(Recorder {
        workload_status: Some(7),
        events: "ALLOC 0x100-0x3138 [size=12345]: a\nALLOC 0x4000-0x14931 [size=67890]: b\nFREE  0x4000: b\n",
        scan_status: Some(1),
        scan_stdout: "Process 8: 1 leak for 12345 total leaked bytes.\n",
        ..Recorder::default()
    })
    .ok()
    .unwrap();
    assert_eq!(exit7.exit_code, 7);
    assert_eq!(exit7.manifest["exit_status"], 7);
    assert_eq!(exit7.run_json["exit_status"], 7);
    assert_eq!(exit7.summary_json["total_allocations"], 2);
    assert_eq!(exit7.summary_json["peak_heap_bytes"], 80235);
    assert_eq!(exit7.summary_json["leaked_bytes"], 12345);
    assert!(dir7.path().join("profile.raw.memgraph").is_file());
    assert!(dir7.path().join("profile.raw.malloc_history").is_file());
    assert!(dir7.path().join("profile.raw.leaks").is_file());
}

#[test]
fn handles_workload_signal_and_cancellation_with_and_without_graph() {
    // Signal with graph (e.g. abort() intercepted by libLeaksAtExit before SIGABRT).
    let (aborted, dir_abort) = run_with_recorder(Recorder {
        workload_status: Some(-6),
        ..Recorder::default()
    })
    .ok()
    .unwrap();
    assert_eq!(aborted.exit_code, 134);
    assert_eq!(aborted.manifest["exit_status"], -6);
    assert_eq!(aborted.run_json["exit_status"], -6);
    assert!(dir_abort.path().join("profile.raw.memgraph").is_file());
    assert!(dir_abort.path().join("summary.json").is_file());

    // Signal without graph (e.g. SIGTERM before _exit).
    let (err, dir_term) = run_with_recorder(Recorder {
        workload_status: Some(-15),
        trigger_stop: false,
        ..Recorder::default()
    })
    .err()
    .unwrap();
    assert!(err.contains("signal 15"), "{err}");
    assert!(!dir_term.path().join("run.json").exists());
    assert!(!dir_term.path().join("summary.json").exists());
    assert!(dir_term.path().join("tool-errors.log").is_file());

    // Parent cancellation with graph (child handled SIGINT and exited 130).
    let (cancelled_with_graph, dir_cancel_ok) = run_with_recorder(Recorder {
        workload_status: Some(130),
        cancellation_signal: Some(2),
        ..Recorder::default()
    })
    .ok()
    .unwrap();
    assert_eq!(cancelled_with_graph.exit_code, 130);
    assert_eq!(cancelled_with_graph.manifest["exit_status"], 130);
    assert_eq!(cancelled_with_graph.run_json["exit_status"], 130);
    assert!(dir_cancel_ok.path().join("profile.raw.memgraph").is_file());
    assert!(dir_cancel_ok.path().join("summary.json").is_file());

    // Parent cancellation takes CLI exit precedence even if child exited 0 after capture.
    let (cancelled_exit0, _dir) = run_with_recorder(Recorder {
        workload_status: Some(0),
        cancellation_signal: Some(2),
        ..Recorder::default()
    })
    .ok()
    .unwrap();
    assert_eq!(cancelled_exit0.exit_code, 130);
    assert_eq!(cancelled_exit0.manifest["exit_status"], 0);
    assert_eq!(cancelled_exit0.run_json["exit_status"], 0);

    // Parent cancellation without graph.
    let (err, dir_cancel_missing) = run_with_recorder(Recorder {
        workload_status: Some(-2),
        trigger_stop: false,
        cancellation_signal: Some(2),
        ..Recorder::default()
    })
    .err()
    .unwrap();
    assert!(err.contains("cancelled (signal 2)"), "{err}");
    assert!(!dir_cancel_missing.path().join("run.json").exists());
    assert!(!dir_cancel_missing.path().join("summary.json").exists());
}

#[test]
fn distinguishes_recorder_failure_missing_stop_and_scan_failure() {
    // Recorder capture failure (leaks --outputGraph exits 255).
    let (err, dir_rec) = run_with_recorder(Recorder {
        workload_status: Some(0),
        capture_status: Some(255),
        capture_stderr: "leaks[99]: [fatal] Couldn't get task port",
        write_graph: false,
        ..Recorder::default()
    })
    .err()
    .unwrap();
    assert!(err.contains("recorder status Some(255)"), "{err}");
    assert!(err.contains("workload status Some(0)"), "{err}");
    assert!(!dir_rec.path().join("run.json").exists());
    assert!(!dir_rec.path().join("summary.json").exists());

    // Target exited without stopping (e.g. SIP-protected or hardened binary).
    let (err, dir_sip) = run_with_recorder(Recorder {
        workload_status: Some(0),
        trigger_stop: false,
        ..Recorder::default()
    })
    .err()
    .unwrap();
    assert!(err.contains("DYLD_INSERT_LIBRARIES"), "{err}");
    assert!(!dir_sip.path().join("run.json").exists());
    assert!(!dir_sip.path().join("summary.json").exists());

    // Scan failure (leaks --noContent -q fails) preserves raw memgraph on disk.
    let (err, dir_scan) = run_with_recorder(Recorder {
        workload_status: Some(0),
        scan_status: Some(255),
        scan_stdout: "",
        ..Recorder::default()
    })
    .err()
    .unwrap();
    assert!(err.contains("status Some(255)"), "{err}");
    assert!(dir_scan.path().join("profile.raw.memgraph").is_file());
    assert!(!dir_scan.path().join("run.json").exists());
    assert!(!dir_scan.path().join("summary.json").exists());
}

#[test]
fn captures_memgraph_only_once_across_repeated_sigstops() {
    let root = tempfile::tempdir().unwrap();
    let runner = Recorder {
        stop_count: 3,
        ..Recorder::default()
    };
    let cli = Cli::parse_from([
        "hotlap",
        "heap",
        "--json",
        "--out",
        root.path().to_str().unwrap(),
        "--",
        "work load",
        "--flag",
    ]);
    let output = hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos").unwrap();
    assert_eq!(output.exit_code, 0);
    let calls = runner.calls.into_inner().unwrap();
    // Expect workload, one capture `leaks`, one `malloc_history`, one scan `leaks`.
    assert_eq!(calls, vec!["work load", "leaks", "malloc_history", "leaks"]);
}

#[test]
fn rejects_unsupported_controls_and_attach_targets_before_invocation() {
    let cases: Vec<(&[&str], &str)> = vec![
        (&["--frequency", "100", "--", "work load"], "--frequency"),
        (&["--event", "cycles", "--", "work load"], "--event"),
        (&["--call-graph", "fp", "--", "work load"], "--call-graph"),
        (
            &["--symbolizer", "addr2line", "--", "work load"],
            "--symbolizer",
        ),
        (
            &["--duration-secs", "10", "--", "work load"],
            "--duration-secs",
        ),
        (
            &["--offcpu-method", "perf-sched", "--", "work load"],
            "--offcpu-method",
        ),
        (&["--pid", "1234"], "attach targets"),
        (&["--tid", "1234"], "attach targets"),
        (&["--threads-of-pid", "1234"], "attach targets"),
    ];
    for (extra, expected) in cases {
        let root = tempfile::tempdir().unwrap();
        let out_dir = root.path().join("reused-run");
        let mut argv = vec!["hotlap", "heap", "--out", out_dir.to_str().unwrap()];
        argv.extend_from_slice(extra);
        let cli = Cli::parse_from(argv);
        let runner = Recorder::default();
        let error =
            hotlap::run_parsed_cli_with_runner_on_platform(cli, &runner, "macos").unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "args={extra:?} error={error}"
        );
        assert!(
            runner.calls.into_inner().unwrap().is_empty(),
            "invoked tools before validating {extra:?}"
        );
    }
}

#[cfg(target_os = "macos")]
mod native_macos {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const PROBE_C: &str = r#"
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static volatile sig_atomic_t g_got_sigint = 0;

static void handle_sigint(int sig) {
    (void)sig;
    g_got_sigint = 1;
}

__attribute__((noinline)) static void probe_alloc_leaked(void) {
    unsigned char *p = malloc(12345);
    if (!p) _exit(99);
    memset(p, 0x11, 12345);
    p = NULL;
    __asm__ volatile("" : "+r"(p) : : "memory");
}

__attribute__((noinline)) static void probe_alloc_freed(void) {
    unsigned char *q = malloc(67890);
    if (!q) _exit(99);
    memset(q, 0x22, 67890);
    __asm__ volatile("" : : "r"(q) : "memory");
    free(q);
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "exit0_leak";
    probe_alloc_freed();
    if (strcmp(mode, "exit0_clean") == 0) {
        return 0;
    }
    probe_alloc_leaked();
    if (strcmp(mode, "exit0_leak") == 0) {
        return 0;
    }
    if (strcmp(mode, "exit7_leak") == 0) {
        return 7;
    }
    if (strcmp(mode, "abort") == 0) {
        abort();
    }
    if (strcmp(mode, "sigterm") == 0) {
        raise(SIGTERM);
    }
    if (strcmp(mode, "wait_sigint_handle") == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = handle_sigint;
        sigaction(SIGINT, &sa, NULL);
        if (argc > 2) {
            FILE *f = fopen(argv[2], "w");
            if (f) {
                fprintf(f, "%d\n", getpid());
                fclose(f);
            }
        }
        while (!g_got_sigint) {
            usleep(10000);
        }
        return 130;
    }
    if (strcmp(mode, "wait_sigint_default") == 0) {
        if (argc > 2) {
            FILE *f = fopen(argv[2], "w");
            if (f) {
                fprintf(f, "%d\n", getpid());
                fclose(f);
            }
        }
        for (;;) {
            usleep(10000);
        }
    }
    return 0;
}
"#;

    fn compile_probe(dir: &Path) -> PathBuf {
        let src = dir.join("heapprobe.c");
        let bin = dir.join("heapprobe");
        std::fs::write(&src, PROBE_C).unwrap();
        let status = Command::new("cc")
            .args(["-O0", "-g", "-fno-omit-frame-pointer"])
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
            .expect("compile macOS heap probe");
        assert!(status.success(), "cc failed with {status}");
        bin
    }

    fn hotlap_memory(out: &Path, json: bool, probe: &Path, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hotlap"));
        cmd.env_remove("MallocStackLogging");
        cmd.arg("memory");
        if json {
            cmd.arg("--json");
        }
        cmd.arg("--out").arg(out).arg("--").arg(probe).args(args);
        cmd.output().expect("run hotlap memory")
    }

    fn wait_for_file(path: &Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !path.is_file() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn live_macos_heap_preserves_exit_0_exit_7_leaks_and_graphs() {
        let root = tempfile::tempdir().unwrap();
        let probe = compile_probe(root.path());

        // 1. Clean child (exit 0) with 0 leaks.
        let out_clean = root.path().join("clean");
        let clean = hotlap_memory(&out_clean, true, &probe, &["exit0_clean"]);
        assert_eq!(
            clean.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&clean.stderr)
        );
        let clean_stdout: serde_json::Value = serde_json::from_slice(&clean.stdout).unwrap();
        let clean_run: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_clean.join("run.json")).unwrap()).unwrap();
        assert_eq!(clean_stdout, clean_run);
        assert_eq!(clean_run["exit_status"], 0);
        let clean_summary: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_clean.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(clean_summary["leaked_bytes"], 0);

        // 2. Clean child (exit 0) with detected leaks (scan exits 1, CLI and JSON stay 0).
        let out_leak = root.path().join("leak0");
        let leak0 = hotlap_memory(&out_leak, true, &probe, &["exit0_leak"]);
        assert_eq!(
            leak0.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&leak0.stderr)
        );
        let leak0_stdout: serde_json::Value = serde_json::from_slice(&leak0.stdout).unwrap();
        let leak0_run: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_leak.join("run.json")).unwrap()).unwrap();
        assert_eq!(leak0_stdout, leak0_run);
        assert_eq!(leak0_run["exit_status"], 0);
        let leak0_summary: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_leak.join("summary.json")).unwrap()).unwrap();
        assert!(leak0_summary["leaked_bytes"].as_u64().unwrap_or(0) >= 12345);

        // 3. Exit 7 with JSON: CLI, JSON stdout, and run.json all report 7 while preserving graph/history.
        let out_exit7 = root.path().join("exit7-json");
        let exit7 = hotlap_memory(&out_exit7, true, &probe, &["exit7_leak"]);
        assert_eq!(
            exit7.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&exit7.stderr)
        );
        let exit7_stdout: serde_json::Value = serde_json::from_slice(&exit7.stdout).unwrap();
        let exit7_run: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_exit7.join("run.json")).unwrap()).unwrap();
        assert_eq!(exit7_stdout, exit7_run);
        assert_eq!(exit7_run["exit_status"], 7);
        assert!(out_exit7.join("profile.raw.memgraph").is_file());
        let history =
            std::fs::read_to_string(out_exit7.join("profile.raw.malloc_history")).unwrap();
        assert!(history.contains("size=12345") && history.contains("size=67890"));
        assert!(history.contains("probe_alloc_leaked") && history.contains("probe_alloc_freed"));
        let exit7_summary: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_exit7.join("summary.json")).unwrap())
                .unwrap();
        assert!(exit7_summary["leaked_bytes"].as_u64().unwrap_or(0) >= 12345);
        assert!(exit7_summary["peak_heap_bytes"].as_u64().unwrap_or(0) >= 67890);

        // 4. Exit 7 without --json also propagates 7 and writes run.json with exit_status 7.
        let out_exit7_plain = root.path().join("exit7-plain");
        let exit7_plain = hotlap_memory(&out_exit7_plain, false, &probe, &["exit7_leak"]);
        assert_eq!(
            exit7_plain.status.code(),
            Some(7),
            "{}",
            String::from_utf8_lossy(&exit7_plain.stderr)
        );
        let plain_run: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_exit7_plain.join("run.json")).unwrap())
                .unwrap();
        assert_eq!(plain_run["exit_status"], 7);
        assert!(out_exit7_plain.join("profile.raw.memgraph").is_file());
    }

    #[test]
    fn live_macos_heap_handles_signals_and_cancellation_with_and_without_graph() {
        let root = tempfile::tempdir().unwrap();
        let probe = compile_probe(root.path());

        // 1. abort() -> SIGABRT (-6) with graph preserved, CLI exits 134.
        let out_abort = root.path().join("abort");
        let aborted = hotlap_memory(&out_abort, true, &probe, &["abort"]);
        assert_eq!(
            aborted.status.code(),
            Some(134),
            "{}",
            String::from_utf8_lossy(&aborted.stderr)
        );
        let abort_stdout: serde_json::Value = serde_json::from_slice(&aborted.stdout).unwrap();
        let abort_run: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_abort.join("run.json")).unwrap()).unwrap();
        assert_eq!(abort_stdout, abort_run);
        assert_eq!(abort_run["exit_status"], -6);
        assert!(out_abort.join("profile.raw.memgraph").is_file());
        assert!(out_abort.join("summary.json").is_file());

        // 2. SIGTERM -> no graph, CLI exits 1 and JSON reports failure.
        let out_term = root.path().join("sigterm");
        let termed = hotlap_memory(&out_term, true, &probe, &["sigterm"]);
        assert_eq!(termed.status.code(), Some(1));
        let term_stdout: serde_json::Value = serde_json::from_slice(&termed.stdout).unwrap();
        assert_eq!(term_stdout["status"], "failed");
        assert!(
            term_stdout["error"]
                .as_str()
                .is_some_and(|e| e.contains("signal 15")),
            "{term_stdout}"
        );
        assert!(!out_term.join("run.json").exists());
        assert!(!out_term.join("summary.json").exists());

        // 3. Parent SIGINT cancellation WITH graph (workload catches SIGINT and exits 130).
        let out_cancel_graph = root.path().join("cancel-with-graph");
        let ready_graph = root.path().join("ready-graph.pid");
        let child = Command::new(env!("CARGO_BIN_EXE_hotlap"))
            .env_remove("MallocStackLogging")
            .args(["memory", "--json", "--out"])
            .arg(&out_cancel_graph)
            .arg("--")
            .arg(&probe)
            .arg("wait_sigint_handle")
            .arg(&ready_graph)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hotlap for cancellation with graph");
        wait_for_file(&ready_graph, Duration::from_secs(10));
        let pid = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(130),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // CliWriter suppresses terminal stdout after parent cancellation while
        // finalization still writes run.json, summary.json, and raw artifacts.
        assert_eq!(output.stdout, [] as [u8; 0]);
        let cancel_run: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out_cancel_graph.join("run.json")).unwrap())
                .unwrap();
        assert_eq!(cancel_run["exit_status"], 130);
        assert!(out_cancel_graph.join("profile.raw.memgraph").is_file());
        assert!(
            out_cancel_graph
                .join("profile.raw.malloc_history")
                .is_file()
        );
        assert!(out_cancel_graph.join("summary.json").is_file());

        // 4. Parent SIGINT cancellation WITHOUT graph (workload dies on default SIGINT).
        let out_cancel_none = root.path().join("cancel-without-graph");
        let ready_none = root.path().join("ready-none.pid");
        let child = Command::new(env!("CARGO_BIN_EXE_hotlap"))
            .env_remove("MallocStackLogging")
            .args(["memory", "--json", "--out"])
            .arg(&out_cancel_none)
            .arg("--")
            .arg(&probe)
            .arg("wait_sigint_default")
            .arg(&ready_none)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hotlap for cancellation without graph");
        wait_for_file(&ready_none, Duration::from_secs(10));
        let pid = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(130),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!out_cancel_none.join("run.json").exists());
        assert!(!out_cancel_none.join("summary.json").exists());
        let tool_err = std::fs::read_to_string(out_cancel_none.join("tool-errors.log")).unwrap();
        assert!(tool_err.contains("cancelled"), "{tool_err}");
    }
}

#[test]
fn unmatched_initial_free_keeps_measured_events_and_withholds_peak() {
    let (summary, text, manifest) = profile_with_stderr(
        "malloc_history Report Version:  2.0\nProcess: beam.smp [7]\n----\n\
         FREE  0x10: dyld\nALLOC 0x10-0x1f [size=16]: later reuse\nFREE  0x10: release\nBinary Images:\n",
        "",
    ).unwrap();
    assert_eq!(summary["total_allocations"], 1);
    assert_eq!(summary["temporary_allocations"], 1);
    assert_eq!(summary["leaked_bytes"], 16);
    assert!(summary["peak_heap_bytes"].is_null());
    assert!(text.contains("1 unmatched FREE"));
    assert!(
        manifest["diagnostics"]
            .to_string()
            .contains("1 unmatched FREE")
    );
    assert!(profile("malloc_history Report Version:  2.0\n----\nALLOC 0x20 [size=16]: a\nFREE  0x20: b\nFREE  0x20: duplicate\nBinary Images:\n").is_err());
}
